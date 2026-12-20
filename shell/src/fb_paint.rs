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

//! `/bin/fb-paint` (`fb_paint_user`): interactive framebuffer and input test
//! console.
//!
//! The console turns `/dev/fb0` into an operable dashboard instead of a
//! one-shot test card:
//!
//! * live real values: scanout geometry from `FBIOGET_*`, CPU count and
//!   uptime from `/proc/stat` + `/proc/uptime`, memory from `/proc/meminfo`,
//!   and kernel identity from `/proc/version` + `/proc/cmdline`;
//! * an always-visible software mouse cursor that reaches every pixel of the
//!   scanout, with clickable sidebar tabs, quick-action buttons, a drag-to-draw
//!   input pad, and keyboard fallbacks (arrows move, Enter clicks, 1-4 switch
//!   pages, Q exits);
//! * display test patterns (colour bars, grayscale, RGB gradients, geometry,
//!   pixel grid) and a double-buffered motion page with live FPS;
//! * `--smoke`: a deterministic four-page render/exit mode used by CI.
//!
//! It is a standalone `ET_EXEC` ELF started by the shell through
//! `fork`/`execve`, uses raw `ecall`s and exits with `ExitThread`.

#![no_std]
#![no_main]

use blueos_header::syscalls::NR;
use core::{
    arch::asm,
    ffi::{c_char, c_int},
    panic::PanicInfo,
};
use fbui::{
    rgb, text_width, Gfx, LineBuf, BG, BLUE, BORDER, CYAN, DIM, GREEN, HEADER, MUTED, ORANGE, PAD,
    PANEL, PANEL_ALT, PINK, PURPLE, RED, SECTION, SOFT, WHITE, YELLOW,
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

/// Kernel clock ids (BlueOS native numbering, not newlib's).
const KERNEL_CLOCK_MONOTONIC: usize = 1;

/// Interactive redraw budget: events are drained on every frame.
const FRAME_DELAY_MS: usize = 16;
/// Non-interactive CI pass: one frame for each page, then exit.
const SMOKE_FRAMES: u32 = 4;
/// At least one click/drag segment can be changed per rendered frame.
const MAX_STROKES: usize = 192;

/// Linux input-event record layout emitted by the kernel evdev bridge.
const EVENT_SIZE: usize = 24;
/// Probe `/dev/input0..7` so keyboard-first and mouse-first enumeration both
/// find every device.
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

// Linux keycodes from `<linux/input-event-codes.h>`.
const KEY_ESC: u16 = 1;
const KEY_1: u16 = 2;
const KEY_2: u16 = 3;
const KEY_3: u16 = 4;
const KEY_4: u16 = 5;
const KEY_TAB: u16 = 15;
const KEY_Q: u16 = 16;
const KEY_ENTER: u16 = 28;
const KEY_C: u16 = 46;
const KEY_SPACE: u16 = 57;
const KEY_UP: u16 = 103;
const KEY_LEFT: u16 = 105;
const KEY_RIGHT: u16 = 106;
const KEY_DOWN: u16 = 108;

const SELECTED_BG: u32 = 0xff1b_3a5c;
const HOVER_BG: u32 = 0xff1c_3352;
const GRID_LINE: u32 = 0xff16_243c;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    unsafe { raw_syscall(NR::ExitThread as usize, 101, 0, 0) };
    loop {
        core::hint::spin_loop();
    }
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
unsafe extern "C" fn memcmp(lhs: *const u8, rhs: *const u8, len: usize) -> c_int {
    let mut index = 0usize;
    while index < len {
        let a = unsafe { core::ptr::read_volatile(lhs.add(index)) };
        let b = unsafe { core::ptr::read_volatile(rhs.add(index)) };
        if a != b {
            return a as c_int - b as c_int;
        }
        index += 1;
    }
    0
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
    loop {
        core::hint::spin_loop();
    }
}

fn ioctl(fd: usize, request: c_ulong, arg: usize) -> isize {
    unsafe { raw_syscall(NR::Ioctl as usize, fd, request as usize, arg) as isize }
}

fn c_str_eq(arg: *const c_char, expected: &[u8]) -> bool {
    if arg.is_null() {
        return false;
    }
    let bytes = arg.cast::<u8>();
    for (index, &byte) in expected.iter().enumerate() {
        if unsafe { core::ptr::read_volatile(bytes.add(index)) } != byte {
            return false;
        }
    }
    unsafe { core::ptr::read_volatile(bytes.add(expected.len())) == 0 }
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
    "ld a0, 0(sp)",
    "addi a1, sp, 8",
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

fn read_proc_file(path_with_nul: &[u8], buf: &mut [u8]) -> Option<usize> {
    let fd = unsafe {
        raw_syscall(
            NR::Open as usize,
            path_with_nul.as_ptr() as usize,
            O_RDONLY as usize,
            0,
        ) as isize
    };
    if fd < 0 {
        return None;
    }
    let count = unsafe {
        raw_syscall(
            NR::Read as usize,
            fd as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
        ) as isize
    };
    let _ = unsafe { raw_syscall(NR::Close as usize, fd as usize, 0, 0) };
    if count > 0 {
        Some(count as usize)
    } else {
        None
    }
}

fn parse_u64(bytes: &[u8]) -> u64 {
    let mut value = 0u64;
    let mut started = false;
    for &byte in bytes {
        if byte.is_ascii_digit() {
            value = value
                .saturating_mul(10)
                .saturating_add((byte - b'0') as u64);
            started = true;
        } else if started {
            break;
        }
    }
    value
}

fn find_line_value<'a>(buf: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    for line in buf.split(|&byte| byte == b'\n') {
        let mut start = 0usize;
        while start < line.len() && (line[start] == b' ' || line[start] == b'\t') {
            start += 1;
        }
        if line[start..].starts_with(key) {
            return Some(&line[start + key.len()..]);
        }
    }
    None
}

fn copy_trimmed(src: &[u8], dst: &mut [u8; 64]) -> usize {
    let mut end = src.len();
    while end > 0 {
        let byte = src[end - 1];
        if byte == b'\n' || byte == b'\r' || byte == b' ' || byte == b'\t' {
            end -= 1;
        } else {
            break;
        }
    }
    let count = end.min(dst.len());
    dst[..count].copy_from_slice(&src[..count]);
    count
}

fn parse_uptime_ms(buf: &[u8]) -> Option<u64> {
    let mut whole = 0u64;
    let mut fraction = 0u64;
    let mut fraction_digits = 0u32;
    let mut in_fraction = false;
    let mut seen = false;
    for &byte in buf {
        if byte == b'.' {
            if in_fraction {
                return None;
            }
            in_fraction = true;
            continue;
        }
        if byte.is_ascii_digit() {
            seen = true;
            if in_fraction {
                if fraction_digits < 3 {
                    fraction = fraction * 10 + (byte - b'0') as u64;
                    fraction_digits += 1;
                }
            } else {
                whole = whole
                    .saturating_mul(10)
                    .saturating_add((byte - b'0') as u64);
            }
        } else {
            break;
        }
    }
    if !seen {
        return None;
    }
    while fraction_digits < 3 {
        fraction *= 10;
        fraction_digits += 1;
    }
    Some(whole.saturating_mul(1000).saturating_add(fraction))
}

fn count_stat_cpus(buf: &[u8]) -> usize {
    let mut count = 0usize;
    let mut highest = 0usize;
    for line in buf.split(|&byte| byte == b'\n') {
        if line.len() >= 4 && &line[..3] == b"cpu" && line[3].is_ascii_digit() {
            let mut id = 0usize;
            for &byte in &line[3..] {
                if byte.is_ascii_digit() {
                    id = id.saturating_mul(10).saturating_add((byte - b'0') as usize);
                } else {
                    break;
                }
            }
            count += 1;
            if id + 1 > highest {
                highest = id + 1;
            }
        }
    }
    count.max(highest)
}

/// Live values read from the standard proc files. They are refreshed while
/// the console runs, so the dashboard shows real state rather than a snapshot.
struct SysInfo {
    cpu_count: usize,
    cpu_valid: bool,
    mem_total_kb: u64,
    mem_avail_kb: u64,
    mem_used_kb: u64,
    mem_max_kb: u64,
    mem_valid: bool,
    uptime_ms: u64,
    uptime_valid: bool,
    version: [u8; 64],
    version_len: usize,
    cmdline: [u8; 64],
    cmdline_len: usize,
}

impl SysInfo {
    fn new() -> Self {
        Self {
            cpu_count: 0,
            cpu_valid: false,
            mem_total_kb: 0,
            mem_avail_kb: 0,
            mem_used_kb: 0,
            mem_max_kb: 0,
            mem_valid: false,
            uptime_ms: 0,
            uptime_valid: false,
            version: [0u8; 64],
            version_len: 0,
            cmdline: [0u8; 64],
            cmdline_len: 0,
        }
    }

    fn refresh(&mut self) {
        let mut buffer = [0u8; 1024];

        self.cpu_valid = false;
        if let Some(count) = read_proc_file(b"/proc/stat\0", &mut buffer) {
            let cpus = count_stat_cpus(&buffer[..count]);
            if cpus > 0 {
                self.cpu_count = cpus;
                self.cpu_valid = true;
            }
        }

        self.mem_valid = false;
        if let Some(count) = read_proc_file(b"/proc/meminfo\0", &mut buffer) {
            let content = &buffer[..count];
            let total = find_line_value(content, b"MemTotal:")
                .map(parse_u64)
                .unwrap_or(0);
            if total > 0 {
                self.mem_total_kb = total;
                self.mem_avail_kb = find_line_value(content, b"MemAvailable:")
                    .map(parse_u64)
                    .unwrap_or(0);
                self.mem_used_kb = find_line_value(content, b"MemUsed:")
                    .map(parse_u64)
                    .unwrap_or(0);
                self.mem_max_kb = find_line_value(content, b"MemMaxUsed:")
                    .map(parse_u64)
                    .unwrap_or(0);
                self.mem_valid = true;
            }
        }

        self.uptime_valid = false;
        let mut small = [0u8; 128];
        if let Some(ms) = read_proc_file(b"/proc/uptime\0", &mut small)
            .and_then(|count| parse_uptime_ms(&small[..count]))
        {
            self.uptime_ms = ms;
            self.uptime_valid = true;
        }

        if let Some(count) = read_proc_file(b"/proc/version\0", &mut small) {
            self.version_len = copy_trimmed(&small[..count], &mut self.version);
        } else {
            self.version_len = 0;
        }
        if let Some(count) = read_proc_file(b"/proc/cmdline\0", &mut small) {
            self.cmdline_len = copy_trimmed(&small[..count], &mut self.cmdline);
        } else {
            self.cmdline_len = 0;
        }
    }

    fn version_str(&self) -> &str {
        core::str::from_utf8(&self.version[..self.version_len]).unwrap_or("")
    }

    fn cmdline_str(&self) -> &str {
        core::str::from_utf8(&self.cmdline[..self.cmdline_len]).unwrap_or("")
    }

    fn short_version(&self) -> &str {
        let full = self.version_str();
        let mut spaces = 0usize;
        let mut end = full.len();
        for (index, &byte) in full.as_bytes().iter().enumerate() {
            if byte == b' ' {
                spaces += 1;
                if spaces == 2 {
                    end = index;
                    break;
                }
            }
        }
        let end = end.min(20);
        full.get(..end).unwrap_or(full)
    }
}

struct FbInfo {
    width: i32,
    height: i32,
    bpp: u32,
    line: usize,
    smem_len: usize,
    yres_virtual: u32,
    double_buffered: bool,
    id: [u8; 16],
    id_len: usize,
}

impl FbInfo {
    fn driver_id(&self) -> &str {
        core::str::from_utf8(&self.id[..self.id_len]).unwrap_or("fb")
    }

    fn stride_bytes(&self) -> usize {
        self.line * 4
    }

    fn smem_mb(&self) -> u64 {
        self.smem_len as u64 / (1024 * 1024)
    }
}

/// Decoded pointer / keyboard state. Events come from every opened
/// `/dev/inputN`; a mouse and keyboard are distinguished by event type/code,
/// not by node number.
struct InputState {
    fds: [isize; MAX_INPUTS],
    nodes: usize,
    width: i32,
    height: i32,
    x: i32,
    y: i32,
    events: u32,
    clicks: u32,
    pressed: bool,
    click_edge: bool,
    click_x: i32,
    click_y: i32,
    quit: bool,
    page_request: i32,
    next_page: bool,
    clear_request: bool,
    action_request: bool,
    last_key: u16,
}

impl InputState {
    fn new(width: i32, height: i32) -> Self {
        Self {
            fds: [-1; MAX_INPUTS],
            nodes: 0,
            width,
            height,
            x: width / 2,
            y: height / 2,
            events: 0,
            clicks: 0,
            pressed: false,
            click_edge: false,
            click_x: width / 2,
            click_y: height / 2,
            quit: false,
            page_request: -1,
            next_page: false,
            clear_request: false,
            action_request: false,
            last_key: 0,
        }
    }

    fn open(&mut self) {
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
            self.fds[index] = fd;
            if fd >= 0 {
                self.nodes += 1;
            }
        }
    }

    fn clamp(&mut self) {
        let max_x = (self.width - 1).max(0);
        let max_y = (self.height - 1).max(0);
        if self.x < 0 {
            self.x = 0;
        }
        if self.x > max_x {
            self.x = max_x;
        }
        if self.y < 0 {
            self.y = 0;
        }
        if self.y > max_y {
            self.y = max_y;
        }
    }

    fn queue_click(&mut self, x: i32, y: i32) {
        if !self.click_edge {
            self.click_edge = true;
            self.click_x = x;
            self.click_y = y;
        }
    }

    fn perform_key(&mut self, code: u16, value: i32) {
        if value != 1 && value != 2 {
            return;
        }
        self.last_key = code;
        match code {
            KEY_ESC | KEY_Q => self.quit = true,
            KEY_1 => self.page_request = 0,
            KEY_2 => self.page_request = 1,
            KEY_3 => self.page_request = 2,
            KEY_4 => self.page_request = 3,
            KEY_TAB => self.next_page = true,
            KEY_C => self.clear_request = true,
            KEY_SPACE => self.action_request = true,
            KEY_ENTER => self.queue_click(self.x, self.y),
            KEY_UP => {
                self.y -= 14;
                self.clamp();
            }
            KEY_DOWN => {
                self.y += 14;
                self.clamp();
            }
            KEY_LEFT => {
                self.x -= 14;
                self.clamp();
            }
            KEY_RIGHT => {
                self.x += 14;
                self.clamp();
            }
            _ => {}
        }
    }

    fn drain(&mut self) {
        self.click_edge = false;
        self.page_request = -1;
        self.next_page = false;
        self.clear_request = false;
        self.action_request = false;
        let mut records = [0u8; EVENT_SIZE * 32];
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
                    } else if event_type == EV_ABS && code == ABS_X {
                        self.x = if value <= 32767 {
                            value.max(0) * (self.width - 1).max(0) / 32767
                        } else {
                            value
                        };
                        self.clamp();
                    } else if event_type == EV_ABS && code == ABS_Y {
                        self.y = if value <= 32767 {
                            value.max(0) * (self.height - 1).max(0) / 32767
                        } else {
                            value
                        };
                        self.clamp();
                    } else if event_type == EV_KEY && (code == BTN_LEFT || code == BTN_TOUCH) {
                        if value > 0 && !self.pressed {
                            self.pressed = true;
                            self.clicks = self.clicks.saturating_add(1);
                            self.queue_click(self.x, self.y);
                        } else if value == 0 {
                            self.pressed = false;
                        }
                    } else if event_type == EV_KEY {
                        self.perform_key(code, value);
                    }
                }
                if count < records.len() {
                    break;
                }
            }
        }
        self.clamp();
    }
}

#[derive(Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    fn right(&self) -> i32 {
        self.x + self.w
    }

    fn bottom(&self) -> i32 {
        self.y + self.h
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Dashboard = 0,
    Display = 1,
    Input = 2,
    Motion = 3,
}

impl Page {
    fn from_index(index: usize) -> Self {
        match index {
            0 => Page::Dashboard,
            1 => Page::Display,
            2 => Page::Input,
            _ => Page::Motion,
        }
    }

    fn next(self) -> Self {
        Page::from_index((self as usize + 1) % 4)
    }
}

struct Layout {
    width: i32,
    height: i32,
    margin: i32,
    header_h: i32,
    compact: bool,
    large: bool,
    sidebar: Rect,
    nav: [Rect; 4],
    quit: Rect,
    main: Rect,
    page_title_h: i32,
    page_button_h: i32,
    dash_cards: [Rect; 4],
    dash_buttons: [Rect; 4],
    page_buttons: [Rect; 2],
    display_area: Rect,
    canvas: Rect,
    input_info: Rect,
    motion_area: Rect,
}

impl Layout {
    fn new(width: i32, height: i32) -> Self {
        let compact = width < 900 || height < 600;
        let large = width >= 1200 || height >= 900;
        let margin = if compact {
            12
        } else if large {
            24
        } else {
            20
        };
        let header_h = if compact {
            52
        } else if large {
            72
        } else {
            64
        };
        let sidebar_w = if compact {
            164
        } else if large {
            232
        } else {
            196
        };
        let sidebar = Rect::new(
            margin,
            header_h + margin,
            sidebar_w,
            height - header_h - 2 * margin,
        );
        let nav_pad_x = if compact {
            6
        } else if large {
            10
        } else {
            8
        };
        let nav_gap = if compact {
            6
        } else if large {
            10
        } else {
            8
        };
        let nav_h = if compact {
            34
        } else if large {
            54
        } else {
            42
        };
        let mut nav = [Rect::new(0, 0, 0, 0); 4];
        let nav_top = sidebar.y
            + if compact {
                8
            } else if large {
                16
            } else {
                12
            };
        for (index, slot) in nav.iter_mut().enumerate() {
            *slot = Rect::new(
                sidebar.x + nav_pad_x,
                nav_top + index as i32 * (nav_h + nav_gap),
                sidebar.w - 2 * nav_pad_x,
                nav_h,
            );
        }
        let quit_h = if compact {
            34
        } else if large {
            54
        } else {
            42
        };
        let quit = Rect::new(
            sidebar.x + nav_pad_x,
            sidebar.bottom() - nav_pad_x - quit_h,
            sidebar.w - 2 * nav_pad_x,
            quit_h,
        );

        let main_x = sidebar.right() + margin;
        let main = Rect::new(
            main_x,
            header_h + margin,
            width - main_x - margin,
            height - header_h - 2 * margin,
        );

        let page_title_h = if compact {
            22
        } else if large {
            40
        } else {
            30
        };
        let page_button_h = if compact {
            32
        } else if large {
            48
        } else {
            38
        };
        let gap = if compact {
            8
        } else if large {
            14
        } else {
            12
        };

        let buttons_y = main.bottom() - page_button_h;
        let mut dash_buttons = [Rect::new(0, 0, 0, 0); 4];
        let bw = (main.w - 3 * gap) / 4;
        for (index, slot) in dash_buttons.iter_mut().enumerate() {
            let x = main.x + index as i32 * (bw + gap);
            let w = if index == 3 { main.right() - x } else { bw };
            *slot = Rect::new(x, buttons_y, w, page_button_h);
        }

        let cards_top = main.y + page_title_h;
        let cards_h = (buttons_y - gap - cards_top).max(4);
        let card_w = (main.w - gap) / 2;
        let card_h = (cards_h - gap) / 2;
        let cards = [
            Rect::new(main.x, cards_top, card_w, card_h),
            Rect::new(
                main.x + card_w + gap,
                cards_top,
                main.w - card_w - gap,
                card_h,
            ),
            Rect::new(
                main.x,
                cards_top + card_h + gap,
                card_w,
                cards_h - card_h - gap,
            ),
            Rect::new(
                main.x + card_w + gap,
                cards_top + card_h + gap,
                main.w - card_w - gap,
                cards_h - card_h - gap,
            ),
        ];

        let pbw = (main.w - gap) / 2;
        let page_buttons = [
            Rect::new(main.x, buttons_y, pbw, page_button_h),
            Rect::new(
                main.x + pbw + gap,
                buttons_y,
                main.w - pbw - gap,
                page_button_h,
            ),
        ];

        let body_y = main.y + page_title_h;
        let body_h = (buttons_y - gap - body_y).max(4);
        let display_area = Rect::new(main.x, body_y, main.w, body_h);
        let motion_area = display_area;

        let info_w = if main.w >= 850 {
            260
        } else if main.w >= 620 {
            210
        } else {
            176
        };
        let canvas = Rect::new(main.x, body_y, main.w - info_w - gap, body_h);
        let input_info = Rect::new(canvas.right() + gap, body_y, info_w, body_h);

        Self {
            width,
            height,
            margin,
            header_h,
            compact,
            large,
            sidebar,
            nav,
            quit,
            main,
            page_title_h,
            page_button_h,
            dash_cards: cards,
            dash_buttons,
            page_buttons,
            display_area,
            canvas,
            input_info,
            motion_area,
        }
    }
}

#[derive(Clone, Copy)]
struct Stroke {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: u32,
}

struct AppState {
    page: Page,
    pattern: u32,
    anim_running: bool,
    anim_tick: u64,
    strokes: [Stroke; MAX_STROKES],
    stroke_len: usize,
    stroke_color: usize,
    drawing: bool,
    last_draw: (i32, i32),
    reset_counters: bool,
    quit: bool,
}

impl AppState {
    fn new() -> Self {
        Self {
            page: Page::Dashboard,
            pattern: 0,
            anim_running: true,
            anim_tick: 0,
            strokes: [Stroke {
                x0: 0,
                y0: 0,
                x1: 0,
                y1: 0,
                color: 0,
            }; MAX_STROKES],
            stroke_len: 0,
            stroke_color: 0,
            drawing: false,
            last_draw: (0, 0),
            reset_counters: false,
            quit: false,
        }
    }

    fn push_stroke(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        if self.stroke_len >= MAX_STROKES {
            return;
        }
        const COLORS: [u32; 6] = [CYAN, YELLOW, GREEN, PINK, ORANGE, PURPLE];
        let color = COLORS[self.stroke_color % COLORS.len()];
        self.strokes[self.stroke_len] = Stroke {
            x0,
            y0,
            x1,
            y1,
            color,
        };
        self.stroke_len += 1;
    }
}

fn draw_button(
    g: &mut Gfx,
    rect: Rect,
    label: &str,
    active: bool,
    hovered: bool,
    accent: u32,
    scale: i32,
) {
    let bg = if active {
        SELECTED_BG
    } else if hovered {
        HOVER_BG
    } else {
        PANEL_ALT
    };
    let border = if active || hovered { accent } else { BORDER };
    g.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
    g.frame_rect(
        rect.x,
        rect.y,
        rect.w,
        rect.h,
        if active || hovered { 2 } else { 1 },
        border,
    );
    if active {
        g.fill_rect(rect.x + 2, rect.y + 2, 4, rect.h - 4, accent);
    }
    let tw = text_width(label, scale);
    let tx = (rect.x + (rect.w - tw) / 2).max(rect.x + 4);
    let ty = rect.y + (rect.h - 7 * scale) / 2;
    g.text_fit(
        tx,
        ty,
        scale,
        rect.w - 8,
        if active || hovered { WHITE } else { SOFT },
        label,
    );
}

fn push_mmss(line: &mut LineBuf, total_ms: u64) {
    let total_seconds = total_ms / 1000;
    let minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    line.push_u64(minutes);
    line.push_byte(b':');
    if seconds < 10 {
        line.push_byte(b'0');
    }
    line.push_u64(seconds);
}

fn draw_chrome(
    g: &mut Gfx,
    l: &Layout,
    state: &AppState,
    info: &FbInfo,
    sys: &SysInfo,
    input: &InputState,
    uptime_ms: u64,
    fps: u32,
    flips: u64,
) {
    g.clear(BG);
    g.fill_rect(0, 0, l.width, l.header_h, HEADER);
    g.fill_rect(0, l.header_h - 4, l.width, 4, CYAN);
    g.fill_rect(0, l.header_h - 7, l.width, 2, PURPLE);

    let title_scale = if l.large {
        3
    } else if l.compact {
        1
    } else {
        2
    };
    let title_y = (l.header_h - 7 * title_scale) / 2;
    let title = "BLUEKERNEL RV64 / TEST CONSOLE";
    g.text_fit(l.margin, title_y, title_scale, l.width / 2, WHITE, title);

    let stats_scale = if l.large { 2 } else { 1 };
    let mut line = LineBuf::new();
    line.push_str("FPS ");
    line.push_usize(fps as usize);
    line.push_str(" / UP ");
    push_mmss(&mut line, uptime_ms);
    let stats_w = text_width(line.as_str(), stats_scale);
    let stats_x = (l.width - l.margin - stats_w).max(l.margin);
    g.text_fit(
        stats_x,
        (l.header_h - 7 * stats_scale) / 2,
        stats_scale,
        l.width - l.margin - stats_x,
        CYAN,
        line.as_str(),
    );

    // Sidebar panel.
    g.fill_rect(l.sidebar.x, l.sidebar.y, l.sidebar.w, l.sidebar.h, PANEL);
    g.frame_rect(
        l.sidebar.x,
        l.sidebar.y,
        l.sidebar.w,
        l.sidebar.h,
        2,
        BORDER,
    );

    let nav_labels = ["DASHBOARD", "DISPLAY TEST", "INPUT TEST", "MOTION TEST"];
    let nav_accents = [CYAN, PINK, GREEN, YELLOW];
    let nav_scale = if l.large { 2 } else { 1 };
    for (index, &label) in nav_labels.iter().enumerate() {
        let rect = l.nav[index];
        let active = state.page as usize == index;
        let hovered = rect.contains(input.x, input.y);
        draw_button(
            g,
            rect,
            label,
            active,
            hovered,
            nav_accents[index],
            nav_scale,
        );
        let mut number = LineBuf::new();
        number.push_str("0");
        number.push_usize(index + 1);
        g.text_fit(
            rect.x + 8,
            rect.y + 6,
            1,
            rect.w - 16,
            if active { WHITE } else { MUTED },
            number.as_str(),
        );
    }

    let status_top = l.nav[3].bottom() + if l.compact { 8 } else { 12 };
    let status_bottom = l.quit.y - if l.compact { 8 } else { 12 };
    if status_bottom - status_top >= 36 {
        let rect = Rect::new(
            l.sidebar.x + if l.compact { 6 } else { 10 },
            status_top,
            l.sidebar.w - if l.compact { 12 } else { 20 },
            status_bottom - status_top,
        );
        g.fill_rect(rect.x, rect.y, rect.w, rect.h, PANEL_ALT);
        g.frame_rect(rect.x, rect.y, rect.w, rect.h, 1, BORDER);
        let scale = if l.large { 2 } else { 1 };
        let step = 7 * scale + if l.compact { 5 } else { 7 };
        let x = rect.x + 8;
        let max_w = rect.w - 16;
        let mut y = rect.y + 8;

        line = LineBuf::new();
        line.push_str("POINTER ");
        line.push_str(if input.nodes > 0 { "READY" } else { "NO INPUT" });
        g.text_fit(
            x,
            y,
            scale,
            max_w,
            if input.nodes > 0 { GREEN } else { RED },
            line.as_str(),
        );
        y += step;

        line = LineBuf::new();
        line.push_str("X ");
        line.push_usize(input.x.max(0) as usize);
        line.push_str(" Y ");
        line.push_usize(input.y.max(0) as usize);
        g.text_fit(x, y, scale, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("EVENTS ");
        line.push_usize(input.events as usize);
        g.text_fit(x, y, scale, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("CLICKS ");
        line.push_usize(input.clicks as usize);
        g.text_fit(x, y, scale, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("NODES ");
        line.push_usize(input.nodes);
        g.text_fit(x, y, scale, max_w, SOFT, line.as_str());
        y += step;

        if y + 7 * scale <= rect.bottom() - 4 {
            line = LineBuf::new();
            line.push_str("KEY ");
            line.push_usize(input.last_key as usize);
            g.text_fit(x, y, scale, max_w, MUTED, line.as_str());
        }
        if y + 2 * step <= rect.bottom() - 4 {
            g.text_fit(x, y + step, scale, max_w, MUTED, "ARROWS MOVE");
        }
    }

    let quit_hovered = l.quit.contains(input.x, input.y);
    draw_button(
        g,
        l.quit,
        "QUIT TEST",
        false,
        quit_hovered,
        RED,
        if l.large { 2 } else { 1 },
    );

    // A tiny real mode line under the header keeps the footer free for actions.
    let _ = info;
}

fn draw_dashboard(
    g: &mut Gfx,
    l: &Layout,
    state: &AppState,
    info: &FbInfo,
    sys: &SysInfo,
    input: &InputState,
    uptime_ms: u64,
    fps: u32,
    frame: u64,
    flips: u64,
    yoffset: usize,
) {
    let title_scale = if l.large {
        3
    } else if l.compact {
        1
    } else {
        2
    };
    g.text_fit(
        l.main.x,
        l.main.y,
        title_scale,
        l.main.w - 12,
        WHITE,
        "SYSTEM DASHBOARD",
    );
    let tag = "LIVE REAL PARAMETERS / REFRESH 500MS";
    let tag_w = text_width(tag, 1);
    if tag_w + text_width("SYSTEM DASHBOARD", title_scale) + 16 < l.main.w {
        g.text(
            l.main.right() - tag_w,
            l.main.y + (7 * title_scale - 7) / 2,
            1,
            CYAN,
            tag,
        );
    }

    let pad = if l.compact {
        8
    } else if l.large {
        18
    } else {
        12
    };
    let title_s = if l.large { 2 } else { 1 };
    let big_s = if l.large { 3 } else { 2 };
    let line_s = if l.large { 2 } else { 1 };
    let step = if l.large {
        28
    } else if l.compact {
        12
    } else {
        20
    };
    let swatch_colors = [WHITE, YELLOW, CYAN, GREEN, PINK, RED, BLUE, 0xff00_0000];

    // ---- Card 0: display ----
    {
        let c = l.dash_cards[0];
        g.fill_rect(c.x, c.y, c.w, c.h, PANEL);
        g.frame_rect(c.x, c.y, c.w, c.h, 2, BORDER);
        g.fill_rect(c.x + 2, c.y + 2, 4, c.h - 4, CYAN);
        let x = c.x + pad + 6;
        let max_w = c.w - 2 * pad - 6;
        let mut y = c.y + pad;
        g.text_fit(x, y, title_s, max_w, CYAN, "DISPLAY / FRAMEBUFFER");
        y += 7 * title_s + if l.compact { 4 } else { 8 };
        let mut line = LineBuf::new();
        line.push_usize(info.width as usize);
        line.push_byte(b'X');
        line.push_usize(info.height as usize);
        line.push_str(" / ");
        line.push_usize(info.bpp as usize);
        line.push_str("BPP");
        g.text_fit(x, y, big_s, max_w, WHITE, line.as_str());
        y += 7 * big_s + if l.compact { 4 } else { 8 };

        line = LineBuf::new();
        line.push_str("STRIDE ");
        line.push_usize(info.stride_bytes());
        line.push_str(" B / ");
        line.push_usize(info.line);
        line.push_str(" PX");
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("SMEM ");
        line.push_u64(info.smem_mb());
        line.push_str(" MB / YVIRT ");
        line.push_usize(info.yres_virtual as usize);
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        if info.double_buffered {
            line.push_str("BUFFER DOUBLE 2X / YOFF ");
        } else {
            line.push_str("BUFFER SINGLE / YOFF ");
        }
        line.push_usize(yoffset);
        g.text_fit(
            x,
            y,
            line_s,
            max_w,
            if info.double_buffered { GREEN } else { YELLOW },
            line.as_str(),
        );
        y += step;

        line = LineBuf::new();
        line.push_str("DRIVER ");
        line.push_str(info.driver_id());
        line.push_str(" / MMAP SHARED");
        g.text_fit(x, y, line_s, max_w, MUTED, line.as_str());

        let swatch_h = if l.compact {
            14
        } else if l.large {
            34
        } else {
            22
        };
        let swatch_y = c.bottom() - pad - swatch_h - 12;
        if swatch_y > y + step {
            let sw = max_w / swatch_colors.len() as i32;
            for (index, &color) in swatch_colors.iter().enumerate() {
                let w = if index + 1 == swatch_colors.len() {
                    max_w - sw * index as i32
                } else {
                    sw
                };
                g.fill_rect(x + index as i32 * sw, swatch_y, w, swatch_h, color);
            }
            g.frame_rect(x - 1, swatch_y - 1, max_w + 2, swatch_h + 2, 1, BORDER);
            g.text_fit(
                x,
                swatch_y + swatch_h + 2,
                1,
                max_w,
                MUTED,
                "BGRX8888 / 8 COLOUR PROOF",
            );
        }
    }

    // ---- Card 1: memory ----
    {
        let c = l.dash_cards[1];
        g.fill_rect(c.x, c.y, c.w, c.h, PANEL);
        g.frame_rect(c.x, c.y, c.w, c.h, 2, BORDER);
        g.fill_rect(c.x + 2, c.y + 2, 4, c.h - 4, GREEN);
        let x = c.x + pad + 6;
        let max_w = c.w - 2 * pad - 6;
        let mut y = c.y + pad;
        g.text_fit(x, y, title_s, max_w, GREEN, "MEMORY / LIVE PROC");
        y += 7 * title_s + if l.compact { 4 } else { 8 };

        let used_mb = sys.mem_used_kb / 1024;
        let total_mb = sys.mem_total_kb / 1024;
        let avail_mb = sys.mem_avail_kb / 1024;
        let max_mb = sys.mem_max_kb / 1024;
        let percent = sys
            .mem_used_kb
            .saturating_mul(100)
            .checked_div(sys.mem_total_kb)
            .unwrap_or(0)
            .min(100);
        let mut line = LineBuf::new();
        if sys.mem_valid {
            line.push_u64(used_mb);
            line.push_str(" / ");
            line.push_u64(total_mb);
            line.push_str(" MB");
        } else {
            line.push_str("PROC MEMINFO N/A");
        }
        g.text_fit(x, y, big_s, max_w, WHITE, line.as_str());
        y += 7 * big_s + if l.compact { 4 } else { 8 };

        line = LineBuf::new();
        line.push_str("AVAILABLE ");
        line.push_u64(avail_mb);
        line.push_str(" MB");
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("MAX USED ");
        line.push_u64(max_mb);
        line.push_str(" MB / ");
        line.push_usize(percent as usize);
        line.push_str("%");
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("TOTAL ");
        line.push_u64(total_mb);
        line.push_str(" MB / SOURCE /PROC/MEMINFO");
        g.text_fit(x, y, line_s, max_w, MUTED, line.as_str());
        y += step;

        let bar_h = if l.compact {
            12
        } else if l.large {
            26
        } else {
            18
        };
        let bar_y = (c.bottom() - pad - bar_h).min(y + 4);
        if bar_y > y {
            g.fill_rect(x, bar_y, max_w, bar_h, SECTION);
            g.frame_rect(x, bar_y, max_w, bar_h, 1, BORDER);
            let fill_w = ((max_w - 4) as u64 * percent / 100) as i32;
            if fill_w > 0 {
                g.fill_rect(x + 2, bar_y + 2, fill_w, bar_h - 4, GREEN);
            }
        }
    }

    // ---- Card 2: CPU / uptime / input ----
    {
        let c = l.dash_cards[2];
        g.fill_rect(c.x, c.y, c.w, c.h, PANEL);
        g.frame_rect(c.x, c.y, c.w, c.h, 2, BORDER);
        g.fill_rect(c.x + 2, c.y + 2, 4, c.h - 4, PURPLE);
        let x = c.x + pad + 6;
        let max_w = c.w - 2 * pad - 6;
        let mut y = c.y + pad;
        g.text_fit(x, y, title_s, max_w, PURPLE, "CPU / UPTIME / INPUT");
        y += 7 * title_s + if l.compact { 4 } else { 8 };
        let mut line = LineBuf::new();
        if sys.cpu_valid {
            line.push_usize(sys.cpu_count);
            line.push_str(" HARTS ONLINE");
        } else {
            line.push_str("CPU INFO N/A");
        }
        g.text_fit(x, y, big_s, max_w, WHITE, line.as_str());
        y += 7 * big_s + if l.compact { 4 } else { 8 };

        line = LineBuf::new();
        line.push_str("UPTIME ");
        push_mmss(&mut line, uptime_ms);
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("FPS ");
        line.push_usize(fps as usize);
        line.push_str(" / FRAME ");
        line.push_u64(frame);
        line.push_str(" / FLIP ");
        line.push_u64(flips);
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("INPUT ");
        line.push_usize(input.nodes);
        line.push_str(" NODES / EVENTS ");
        line.push_usize(input.events as usize);
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("CLICKS ");
        line.push_usize(input.clicks as usize);
        line.push_str(" / LAST KEY ");
        line.push_usize(input.last_key as usize);
        g.text_fit(x, y, line_s, max_w, MUTED, line.as_str());
        y += step;

        g.text_fit(x, y, line_s, max_w, MUTED, "SOURCE /PROC/STAT + CLOCK");
    }

    // ---- Card 3: kernel / version ----
    {
        let c = l.dash_cards[3];
        g.fill_rect(c.x, c.y, c.w, c.h, PANEL);
        g.frame_rect(c.x, c.y, c.w, c.h, 2, BORDER);
        g.fill_rect(c.x + 2, c.y + 2, 4, c.h - 4, YELLOW);
        let x = c.x + pad + 6;
        let max_w = c.w - 2 * pad - 6;
        let mut y = c.y + pad;
        g.text_fit(x, y, title_s, max_w, YELLOW, "KERNEL / REAL VERSION");
        y += 7 * title_s + if l.compact { 4 } else { 8 };
        let short = sys.short_version();
        g.text_fit(
            x,
            y,
            big_s,
            max_w,
            WHITE,
            if short.is_empty() {
                "VERSION N/A"
            } else {
                short
            },
        );
        y += 7 * big_s + if l.compact { 4 } else { 8 };

        let mut line = LineBuf::new();
        line.push_str("VERSION ");
        line.push_str(sys.version_str());
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("CMDLINE ");
        let cmdline = sys.cmdline_str();
        line.push_str(if cmdline.is_empty() {
            "(EMPTY)"
        } else {
            cmdline
        });
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("DISPLAY ");
        line.push_str(info.driver_id());
        line.push_str(" / 2D BGRX8888");
        g.text_fit(x, y, line_s, max_w, MUTED, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("SESSION ELAPSED ");
        push_mmss(&mut line, uptime_ms);
        g.text_fit(x, y, line_s, max_w, MUTED, line.as_str());
        y += step;

        g.text_fit(x, y, line_s, max_w, MUTED, "SOURCE /PROC/VERSION + CMDLINE");
    }

    // Quick action row.
    let labels = ["INPUT TEST", "DISPLAY TEST", "MOTION TEST", "QUIT"];
    let accents = [GREEN, PINK, YELLOW, RED];
    let button_scale = if l.large { 2 } else { 1 };
    for index in 0..4 {
        let rect = l.dash_buttons[index];
        let hovered = rect.contains(input.x, input.y);
        draw_button(
            g,
            rect,
            labels[index],
            false,
            hovered,
            accents[index],
            button_scale,
        );
    }

    let _ = state;
}

fn draw_display_page(g: &mut Gfx, l: &Layout, state: &AppState, info: &FbInfo, input: &InputState) {
    let title_scale = if l.large {
        3
    } else if l.compact {
        1
    } else {
        2
    };
    g.text_fit(
        l.main.x,
        l.main.y,
        title_scale,
        l.main.w / 2,
        WHITE,
        "DISPLAY TEST CARD",
    );
    let mut line = LineBuf::new();
    line.push_str("PATTERN ");
    line.push_usize(state.pattern as usize + 1);
    line.push_str("/2 / ");
    line.push_usize(info.width as usize);
    line.push_byte(b'X');
    line.push_usize(info.height as usize);
    line.push_str(" / ");
    line.push_usize(info.bpp as usize);
    line.push_str("BPP");
    let tag_w = text_width(line.as_str(), 1);
    if tag_w + text_width("DISPLAY TEST CARD", title_scale) + 16 < l.main.w {
        g.text(
            l.main.right() - tag_w,
            l.main.y + (7 * title_scale - 7) / 2,
            1,
            CYAN,
            line.as_str(),
        );
    }

    let a = l.display_area;
    g.fill_rect(a.x, a.y, a.w, a.h, PANEL);
    g.frame_rect(a.x, a.y, a.w, a.h, 2, BORDER);
    let inner_x = a.x + 12;
    let inner_w = a.w - 24;
    let inner_bottom = a.bottom() - 12;
    let top = a.y + 24;

    if state.pattern == 0 {
        let total_h = (inner_bottom - top).max(80);
        let bars_h = (total_h * 22 / 100).max(28);
        let gray_h = if l.compact {
            12
        } else if l.large {
            28
        } else {
            18
        };
        let rgb_h = (total_h * 17 / 100).max(26);
        let label_h = 11;
        let gap = if l.compact {
            8
        } else if l.large {
            16
        } else {
            12
        };

        let mut y = top;
        g.text(inner_x, y, 1, CYAN, "COLOR BARS / 8 LEVELS");
        y += label_h;
        let bars = [
            WHITE,
            YELLOW,
            CYAN,
            GREEN,
            0xffff_00ff,
            RED,
            BLUE,
            0xff00_0000,
        ];
        let bw = inner_w / 8;
        for (index, &color) in bars.iter().enumerate() {
            let extra = if index == 7 { inner_w - bw * 7 } else { 0 };
            g.fill_rect(inner_x + index as i32 * bw, y, bw + extra, bars_h, color);
        }
        g.frame_rect(inner_x - 2, y - 2, inner_w + 4, bars_h + 4, 2, WHITE);
        y += bars_h + gap;

        g.text(inner_x, y, 1, CYAN, "GRAYSCALE / 32 STEPS");
        y += label_h;
        for step in 0..32i32 {
            let value = (step * 255 / 31) as u8;
            let x0 = inner_x + step * inner_w / 32;
            let x1 = inner_x + (step + 1) * inner_w / 32;
            g.fill_rect(x0, y, x1 - x0, gray_h, rgb(value, value, value));
        }
        g.frame_rect(inner_x - 2, y - 2, inner_w + 4, gray_h + 4, 2, BORDER);
        y += gray_h + gap;

        g.text(inner_x, y, 1, CYAN, "RGB GRADIENTS / R G B");
        y += label_h;
        let block_w = inner_w / 3;
        for yy in 0..rgb_h {
            let gv = (yy * 255 / (rgb_h - 1).max(1)) as u8;
            for xx in 0..block_w {
                let rv = (xx * 255 / (block_w - 1).max(1)) as u8;
                let bv = ((xx + yy) * 255 / (block_w + rgb_h - 2).max(1)) as u8;
                g.put(inner_x + xx, y + yy, rgb(rv, 0, 0));
                g.put(inner_x + block_w + xx, y + yy, rgb(0, gv, 0));
                g.put(inner_x + 2 * block_w + xx, y + yy, rgb(0, 0, bv));
            }
            if block_w * 3 < inner_w {
                g.fill_rect(
                    inner_x + 3 * block_w,
                    y + yy,
                    inner_w - 3 * block_w,
                    1,
                    0xff00_0000,
                );
            }
        }
        g.frame_rect(inner_x - 2, y - 2, inner_w + 4, rgb_h + 4, 2, BORDER);
        y += rgb_h + gap;

        g.text(inner_x, y, 1, CYAN, "GEOMETRY / CHECKER LINES CIRCLES TEXT");
        y += label_h;
        let geom_h = inner_bottom - y;
        if geom_h > 24 {
            g.fill_rect(inner_x, y, inner_w, geom_h, PANEL_ALT);
            g.frame_rect(inner_x, y, inner_w, geom_h, 2, BORDER);
            let content_x = inner_x + 10;
            let content_y = y + 10;
            let content_w = inner_w - 20;
            let content_h = geom_h - 20;
            if content_w > 80 && content_h > 20 {
                let third = (content_w - 20) / 3;
                // Checkerboard.
                let cell = (third / 12).min(content_h / 8).max(3);
                let cols = (third / cell).clamp(1, 12);
                let rows = (content_h / cell).clamp(1, 8);
                let check_w = cols * cell;
                let check_h = rows * cell;
                let check_x = content_x + (third - check_w) / 2;
                let check_y = content_y + (content_h - check_h) / 2;
                for cy in 0..rows {
                    for cx in 0..cols {
                        let color = if (cx + cy) % 2 == 0 {
                            0xffd8_e6ff
                        } else {
                            0xff1b_2f58
                        };
                        g.fill_rect(check_x + cx * cell, check_y + cy * cell, cell, cell, color);
                    }
                }
                // Bresenham lines.
                let line_x0 = content_x + third + 16;
                let line_w = third - 12;
                let line_y0 = content_y + 4;
                let line_y1 = content_y + content_h - 4;
                let line_colors = [WHITE, YELLOW, GREEN, CYAN, RED, PURPLE];
                for (index, &color) in line_colors.iter().enumerate() {
                    let sway = (index as i32 - 2) * (content_h / 12).max(2);
                    if index % 2 == 0 {
                        g.line(
                            line_x0,
                            line_y0 + sway,
                            line_x0 + line_w,
                            line_y1 - sway,
                            color,
                        );
                    } else {
                        g.line(
                            line_x0,
                            line_y1 - sway,
                            line_x0 + line_w,
                            line_y0 + sway,
                            color,
                        );
                    }
                }
                // Concentric circles.
                let circ_cx = content_x + 2 * third + 20 + (content_w - 2 * third - 20) / 2;
                let circ_cy = content_y + content_h / 2;
                let max_r = (content_w - 2 * third - 20).min(content_h).max(8) / 2 - 3;
                if max_r > 5 {
                    g.circle_ring(circ_cx, circ_cy, max_r, 2, CYAN);
                    g.circle_ring(circ_cx, circ_cy, max_r * 2 / 3, 2, YELLOW);
                    g.circle_ring(circ_cx, circ_cy, max_r / 3, 2, RED);
                    g.filled_circle(circ_cx, circ_cy, (max_r / 6).max(2), GREEN);
                }
            }
        }
    } else {
        let top_label = 11;
        let mut y = top;
        g.text(inner_x, y, 1, CYAN, "PIXEL GRID / 16 X 9 COLOUR CELLS");
        y += top_label + 4;
        let grid_h = inner_bottom - y;
        if grid_h > 24 && inner_w > 32 {
            let cols = 16i32;
            let rows = 9i32;
            let cw = inner_w / cols;
            let ch = grid_h / rows;
            for cy in 0..rows {
                for cx in 0..cols {
                    let r = (cx * 255 / (cols - 1)) as u8;
                    let gv = (cy * 255 / (rows - 1)) as u8;
                    let b = ((cx + cy) * 255 / (cols + rows - 2)) as u8;
                    let color = if (cx / 4 + cy / 3) % 2 == 0 {
                        rgb(r, gv, b)
                    } else {
                        rgb(b, r, gv)
                    };
                    g.fill_rect(
                        inner_x + cx * cw,
                        y + cy * ch,
                        cw + if cx == cols - 1 {
                            inner_w - cw * cols
                        } else {
                            0
                        },
                        ch + if cy == rows - 1 {
                            grid_h - ch * rows
                        } else {
                            0
                        },
                        color,
                    );
                }
            }
            for cx in 0..=cols {
                g.fill_rect(
                    inner_x + (cx * cw).min(inner_w - 1),
                    y,
                    1,
                    grid_h,
                    0xff0b_1020,
                );
            }
            for cy in 0..=rows {
                g.fill_rect(
                    inner_x,
                    y + (cy * ch).min(grid_h - 1),
                    inner_w,
                    1,
                    0xff0b_1020,
                );
            }
            let radius = (grid_h / 3).max(8);
            g.circle_ring(inner_x + inner_w / 2, y + grid_h / 2, radius, 2, WHITE);
            g.line(
                inner_x + inner_w / 2 - 8,
                y + grid_h / 2,
                inner_x + inner_w / 2 + 8,
                y + grid_h / 2,
                WHITE,
            );
            g.line(
                inner_x + inner_w / 2,
                y + grid_h / 2 - 8,
                inner_x + inner_w / 2,
                y + grid_h / 2 + 8,
                WHITE,
            );
            g.frame_rect(inner_x - 2, y - 2, inner_w + 4, grid_h + 4, 2, WHITE);
        }
    }

    let hover0 = l.page_buttons[0].contains(input.x, input.y);
    let hover1 = l.page_buttons[1].contains(input.x, input.y);
    draw_button(
        g,
        l.page_buttons[0],
        "NEXT PATTERN",
        false,
        hover0,
        PINK,
        if l.large { 2 } else { 1 },
    );
    draw_button(
        g,
        l.page_buttons[1],
        "GO INPUT TEST",
        false,
        hover1,
        GREEN,
        if l.large { 2 } else { 1 },
    );
}

fn draw_input_page(g: &mut Gfx, l: &Layout, state: &AppState, input: &InputState) {
    let title_scale = if l.large {
        3
    } else if l.compact {
        1
    } else {
        2
    };
    g.text_fit(
        l.main.x,
        l.main.y,
        title_scale,
        l.main.w / 2,
        WHITE,
        "POINTER / INPUT TEST",
    );
    let tag = "MOVE / CLICK / DRAG TO VERIFY POINTER";
    let tag_w = text_width(tag, 1);
    if tag_w + text_width("POINTER / INPUT TEST", title_scale) + 16 < l.main.w {
        g.text(
            l.main.right() - tag_w,
            l.main.y + (7 * title_scale - 7) / 2,
            1,
            CYAN,
            tag,
        );
    }

    // Canvas.
    let c = l.canvas;
    g.fill_rect(c.x, c.y, c.w, c.h, PAD);
    g.frame_rect(c.x, c.y, c.w, c.h, 2, BORDER);
    for x in (c.x + 32..c.right()).step_by(32) {
        g.fill_rect(x, c.y + 2, 1, c.h - 4, GRID_LINE);
    }
    for y in (c.y + 32..c.bottom()).step_by(32) {
        g.fill_rect(c.x + 2, y, c.w - 4, 1, GRID_LINE);
    }
    for index in 0..state.stroke_len {
        let stroke = state.strokes[index];
        if stroke.x0 == stroke.x1 && stroke.y0 == stroke.y1 {
            g.filled_circle(stroke.x0, stroke.y0, 2, stroke.color);
        } else {
            g.line(stroke.x0, stroke.y0, stroke.x1, stroke.y1, stroke.color);
            g.line(
                stroke.x0,
                stroke.y0 + 1,
                stroke.x1,
                stroke.y1 + 1,
                stroke.color,
            );
        }
    }
    g.fill_rect(c.x + 8, c.y + 8, 92, 18, 0xff0d_1830);
    g.frame_rect(c.x + 8, c.y + 8, 92, 18, 1, BORDER);
    g.text(c.x + 14, c.y + 14, 1, CYAN, "DRAW AREA");

    // Info panel.
    let p = l.input_info;
    g.fill_rect(p.x, p.y, p.w, p.h, PANEL);
    g.frame_rect(p.x, p.y, p.w, p.h, 2, BORDER);
    g.fill_rect(p.x + 2, p.y + 2, 4, p.h - 4, GREEN);
    let pad = if l.compact { 8 } else { 12 };
    let scale = if l.large { 2 } else { 1 };
    let step = 7 * scale + if l.compact { 5 } else { 7 };
    let x = p.x + pad + 4;
    let max_w = p.w - 2 * pad - 4;
    let mut y = p.y + pad;
    g.text_fit(
        x,
        y,
        if l.large { 2 } else { 1 },
        max_w,
        GREEN,
        "LIVE INPUT",
    );
    y += 7 * if l.large { 2 } else { 1 } + 8;

    let mut line = LineBuf::new();
    line.push_str("NODES ");
    line.push_usize(input.nodes);
    g.text_fit(x, y, scale, max_w, SOFT, line.as_str());
    y += step;

    line = LineBuf::new();
    line.push_str("PTR ");
    line.push_str(if input.nodes > 0 { "READY" } else { "NO INPUT" });
    g.text_fit(
        x,
        y,
        scale,
        max_w,
        if input.nodes > 0 { GREEN } else { RED },
        line.as_str(),
    );
    y += step;

    line = LineBuf::new();
    line.push_str("X ");
    line.push_usize(input.x.max(0) as usize);
    line.push_str(" Y ");
    line.push_usize(input.y.max(0) as usize);
    g.text_fit(x, y, scale, max_w, WHITE, line.as_str());
    y += step;

    line = LineBuf::new();
    line.push_str("EVENTS ");
    line.push_usize(input.events as usize);
    g.text_fit(x, y, scale, max_w, SOFT, line.as_str());
    y += step;

    line = LineBuf::new();
    line.push_str("CLICKS ");
    line.push_usize(input.clicks as usize);
    g.text_fit(x, y, scale, max_w, SOFT, line.as_str());
    y += step;

    line = LineBuf::new();
    line.push_str("BUTTON ");
    line.push_str(if input.pressed { "DOWN" } else { "UP" });
    g.text_fit(
        x,
        y,
        scale,
        max_w,
        if input.pressed { YELLOW } else { SOFT },
        line.as_str(),
    );
    y += step;

    line = LineBuf::new();
    line.push_str("STROKES ");
    line.push_usize(state.stroke_len);
    line.push_byte(b'/');
    line.push_usize(MAX_STROKES);
    g.text_fit(x, y, scale, max_w, SOFT, line.as_str());
    y += step;

    line = LineBuf::new();
    line.push_str("KEY ");
    line.push_usize(input.last_key as usize);
    g.text_fit(x, y, scale, max_w, MUTED, line.as_str());
    y += step;

    if input.nodes == 0 && y + 3 * step <= p.bottom() - pad {
        y += 4;
        g.text_fit(x, y, scale, max_w, RED, "NO INPUT DEVICE");
        y += step;
        g.text_fit(x, y, scale, max_w, RED, "ADD -DEVICE VIRTIO");
        y += step;
        g.text_fit(x, y, scale, max_w, RED, "-MOUSE-DEVICE + KEYBOARD");
    } else if y + step <= p.bottom() - pad {
        g.text_fit(x, y, 1, max_w, MUTED, "DRAG INSIDE CANVAS");
        y += step;
        if y + step <= p.bottom() - pad {
            g.text_fit(x, y, 1, max_w, MUTED, "ARROWS + ENTER ALSO WORK");
        }
    }

    let hover0 = l.page_buttons[0].contains(input.x, input.y);
    let hover1 = l.page_buttons[1].contains(input.x, input.y);
    draw_button(
        g,
        l.page_buttons[0],
        "CLEAR CANVAS",
        false,
        hover0,
        GREEN,
        if l.large { 2 } else { 1 },
    );
    draw_button(
        g,
        l.page_buttons[1],
        "RESET COUNTERS",
        false,
        hover1,
        YELLOW,
        if l.large { 2 } else { 1 },
    );
}

fn tri_wave(phase: i32, span: i32) -> i32 {
    if span <= 0 {
        return 0;
    }
    let period = span * 2;
    let mut value = phase % period;
    if value < 0 {
        value += period;
    }
    if value <= span {
        value
    } else {
        period - value
    }
}

fn draw_motion_page(
    g: &mut Gfx,
    l: &Layout,
    state: &AppState,
    input: &InputState,
    fps: u32,
    flips: u64,
    yoffset: usize,
) {
    let title_scale = if l.large {
        3
    } else if l.compact {
        1
    } else {
        2
    };
    g.text_fit(
        l.main.x,
        l.main.y,
        title_scale,
        l.main.w / 2,
        WHITE,
        "MOTION / DOUBLE BUFFER",
    );
    let mut tag = LineBuf::new();
    tag.push_str("YOFF ");
    tag.push_usize(yoffset);
    tag.push_str(" / FLIPS ");
    tag.push_u64(flips);
    tag.push_str(" / FPS ");
    tag.push_usize(fps as usize);
    let tag_w = text_width(tag.as_str(), 1);
    if tag_w + text_width("MOTION / DOUBLE BUFFER", title_scale) + 16 < l.main.w {
        g.text(
            l.main.right() - tag_w,
            l.main.y + (7 * title_scale - 7) / 2,
            1,
            CYAN,
            tag.as_str(),
        );
    }

    let a = l.motion_area;
    g.fill_rect(a.x, a.y, a.w, a.h, PANEL);
    g.frame_rect(a.x, a.y, a.w, a.h, 2, BORDER);
    let field = Rect::new(a.x + 12, a.y + 12, a.w - 24, a.h - 24);
    if field.w <= 40 || field.h <= 40 {
        return;
    }
    g.fill_rect(field.x, field.y, field.w, field.h, SECTION);
    g.frame_rect(field.x, field.y, field.w, field.h, 2, BORDER);
    let header_h = 20;
    g.fill_rect(field.x + 2, field.y + 2, field.w - 4, header_h, HEADER);
    let mut line = LineBuf::new();
    line.push_str(if state.anim_running {
        "ANIMATION RUNNING"
    } else {
        "ANIMATION PAUSED"
    });
    line.push_str(" / TICK ");
    line.push_u64(state.anim_tick);
    g.text_fit(
        field.x + 8,
        field.y + 7,
        1,
        field.w - 16,
        if state.anim_running { GREEN } else { YELLOW },
        line.as_str(),
    );

    let inner = Rect::new(
        field.x + 6,
        field.y + header_h + 8,
        field.w - 12,
        field.h - header_h - 16,
    );
    if inner.w <= 20 || inner.h <= 20 {
        return;
    }
    let tick = (state.anim_tick as i32).wrapping_mul(3);
    let colors = [ORANGE, PINK, CYAN, GREEN];
    let sizes = [24i32, 34, 20, 40];
    for (index, &color) in colors.iter().enumerate() {
        let bw = sizes[index].min(inner.w / 5).max(8);
        let bh = (sizes[index] * 3 / 4).min(inner.h / 5).max(8);
        let bx = inner.x + tri_wave(tick * (5 + index as i32) + index as i32 * 97, inner.w - bw);
        let by = inner.y + tri_wave(tick * (4 + index as i32) + index as i32 * 53, inner.h - bh);
        g.fill_rect(bx, by, bw, bh, color);
        g.frame_rect(bx - 1, by - 1, bw + 2, bh + 2, 1, WHITE);
    }

    // Pulsing rings give a second geometry motion independent of the boxes.
    let cx = inner.x + inner.w / 2;
    let cy = inner.y + inner.h / 2;
    let max_r = (inner.w.min(inner.h) / 2 - 4).max(8);
    for ring in 0..3 {
        let phase = state.anim_tick as i32 * 4 + ring * 30;
        let radius = max_r * tri_wave(phase, max_r) / max_r;
        if radius > 2 {
            g.circle_ring(
                cx,
                cy,
                radius,
                2,
                colors[(ring as usize + 1) % colors.len()],
            );
        }
    }
    let scan_x = inner.x + tri_wave(tick * 11, inner.w - 3);
    g.fill_rect(scan_x, inner.y, 3, inner.h, 0xff44_dd88);

    let hover0 = l.page_buttons[0].contains(input.x, input.y);
    let hover1 = l.page_buttons[1].contains(input.x, input.y);
    draw_button(
        g,
        l.page_buttons[0],
        if state.anim_running {
            "PAUSE ANIMATION"
        } else {
            "RESUME ANIMATION"
        },
        false,
        hover0,
        YELLOW,
        if l.large { 2 } else { 1 },
    );
    draw_button(
        g,
        l.page_buttons[1],
        "RESET MOTION",
        false,
        hover1,
        ORANGE,
        if l.large { 2 } else { 1 },
    );
}

fn draw_frame(
    g: &mut Gfx,
    l: &Layout,
    state: &AppState,
    info: &FbInfo,
    sys: &SysInfo,
    input: &InputState,
    uptime_ms: u64,
    fps: u32,
    frame: u64,
    flips: u64,
    yoffset: usize,
) {
    draw_chrome(g, l, state, info, sys, input, uptime_ms, fps, flips);
    match state.page {
        Page::Dashboard => draw_dashboard(
            g, l, state, info, sys, input, uptime_ms, fps, frame, flips, yoffset,
        ),
        Page::Display => draw_display_page(g, l, state, info, input),
        Page::Input => draw_input_page(g, l, state, input),
        Page::Motion => draw_motion_page(g, l, state, input, fps, flips, yoffset),
    }
    let cursor_scale = if l.large { 3 } else { 2 };
    g.arrow_cursor(input.x, input.y, cursor_scale, WHITE, 0xff00_0000);
}

fn clamp_to_canvas(x: i32, y: i32, canvas: Rect) -> (i32, i32) {
    let min_x = canvas.x + 4;
    let max_x = canvas.right() - 5;
    let min_y = canvas.y + 4;
    let max_y = canvas.bottom() - 5;
    (x.max(min_x).min(max_x), y.max(min_y).min(max_y))
}

fn update_drawing(state: &mut AppState, input: &InputState, l: &Layout) {
    if state.page != Page::Input {
        state.drawing = false;
        return;
    }
    let inside = l.canvas.contains(input.x, input.y);
    if input.pressed {
        if !state.drawing {
            if inside {
                let (x, y) = clamp_to_canvas(input.x, input.y, l.canvas);
                state.drawing = true;
                state.last_draw = (x, y);
                state.stroke_color = state.stroke_color.wrapping_add(1);
                state.push_stroke(x, y, x, y);
            }
        } else {
            let (x, y) = clamp_to_canvas(input.x, input.y, l.canvas);
            if (x, y) != state.last_draw {
                state.push_stroke(state.last_draw.0, state.last_draw.1, x, y);
                state.last_draw = (x, y);
            }
        }
    } else {
        state.drawing = false;
    }
}

fn handle_click(state: &mut AppState, input: &InputState, l: &Layout) {
    if !input.click_edge {
        return;
    }
    let x = input.click_x;
    let y = input.click_y;
    if l.quit.contains(x, y) {
        state.quit = true;
        return;
    }
    for (index, rect) in l.nav.iter().enumerate() {
        if rect.contains(x, y) {
            state.page = Page::from_index(index);
            return;
        }
    }
    match state.page {
        Page::Dashboard => {
            for index in 0..4 {
                if l.dash_buttons[index].contains(x, y) {
                    match index {
                        0 => state.page = Page::Input,
                        1 => state.page = Page::Display,
                        2 => state.page = Page::Motion,
                        _ => state.quit = true,
                    }
                    return;
                }
            }
        }
        Page::Display => {
            if l.page_buttons[0].contains(x, y) {
                state.pattern = (state.pattern + 1) % 2;
            } else if l.page_buttons[1].contains(x, y) {
                state.page = Page::Input;
            }
        }
        Page::Input => {
            if l.page_buttons[0].contains(x, y) {
                state.stroke_len = 0;
            } else if l.page_buttons[1].contains(x, y) {
                state.stroke_len = 0;
                state.reset_counters = true;
            }
        }
        Page::Motion => {
            if l.page_buttons[0].contains(x, y) {
                state.anim_running = !state.anim_running;
            } else if l.page_buttons[1].contains(x, y) {
                state.anim_tick = 0;
            }
        }
    }
}

fn process_keys(state: &mut AppState, input: &InputState) {
    if input.quit {
        state.quit = true;
    }
    if input.page_request >= 0 && input.page_request < 4 {
        state.page = Page::from_index(input.page_request as usize);
    }
    if input.next_page {
        state.page = state.page.next();
    }
    if input.clear_request {
        state.stroke_len = 0;
    }
    if input.action_request {
        match state.page {
            Page::Dashboard => state.page = Page::Input,
            Page::Display => state.pattern = (state.pattern + 1) % 2,
            Page::Input => state.stroke_len = 0,
            Page::Motion => state.anim_running = !state.anim_running,
        }
    }
}

fn write_mode_line(info: &FbInfo, prefix: &str) {
    write_str("fb-paint: ");
    write_str(prefix);
    write_str(" ");
    write_dec(info.width as usize);
    write_str("x");
    write_dec(info.height as usize);
    write_str(" ");
    write_dec(info.bpp as usize);
    write_str("bpp ");
    write_dec(info.stride_bytes());
    write_str(" B stride, ");
    write_dec(info.smem_len);
    write_str(" bytes mapped\n");
}

#[unsafe(no_mangle)]
unsafe extern "C" fn fb_paint_main(argc: usize, argv: *const *const c_char) -> ! {
    let mut smoke = false;
    for index in 1..argc {
        let arg = unsafe { *argv.add(index) };
        if c_str_eq(arg, b"--smoke") {
            smoke = true;
        }
    }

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

    let width = var.xres as i32;
    let height = var.yres as i32;
    let bpp = var.bits_per_pixel;
    if width <= 0 || height <= 0 || bpp != 32 {
        fail("geometry", 0);
    }
    if width < 800 || height < 480 {
        fail("geometry-too-small", 0);
    }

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

    let line = pitch(&fix, width as usize);
    let double_buffered = (var.yres_virtual as i32) >= height * 2;
    let mut id = [0u8; 16];
    let mut id_len = 0usize;
    for (index, &byte) in fix.id.iter().enumerate() {
        let byte = byte as u8;
        if byte == 0 {
            break;
        }
        id[index] = byte;
        id_len = index + 1;
    }
    let info = FbInfo {
        width,
        height,
        bpp,
        line,
        smem_len,
        yres_virtual: var.yres_virtual,
        double_buffered,
        id,
        id_len,
    };
    let l = Layout::new(width, height);

    let mut sys = SysInfo::new();
    sys.refresh();

    let mut input = InputState::new(width, height);
    input.open();

    let mut state = AppState::new();
    let launch_ms = now_ms();
    let interactive = !smoke;

    if interactive {
        write_mode_line(&info, "interactive");
        write_str("fb-paint: dashboards + input + display + motion, Q/QUIT to exit\n");
    }

    let total_frames = if smoke { SMOKE_FRAMES } else { u32::MAX };
    let smoke_pages = [Page::Dashboard, Page::Display, Page::Input, Page::Motion];
    let mut frame = 0u64;
    let mut flips = 0u64;
    let mut fps = 0u32;
    let mut fps_window_start = now_ms();
    let mut fps_window_frames = 0u32;
    let mut last_refresh = now_ms();

    while frame < total_frames as u64 {
        let now = now_ms();
        if now.saturating_sub(last_refresh) >= 500 {
            sys.refresh();
            last_refresh = now;
        }
        if smoke {
            state.page = smoke_pages[(frame as usize) % smoke_pages.len()];
        } else {
            input.drain();
            process_keys(&mut state, &input);
            handle_click(&mut state, &input, &l);
            if state.reset_counters {
                input.events = 0;
                input.clicks = 0;
                state.reset_counters = false;
            }
            if state.quit {
                break;
            }
        }
        update_drawing(&mut state, &input, &l);
        if state.anim_running && state.page != Page::Input {
            state.anim_tick = state.anim_tick.wrapping_add(1);
        }

        if now.saturating_sub(fps_window_start) >= 500 {
            let elapsed = now.saturating_sub(fps_window_start);
            fps = (fps_window_frames as u64 * 1000 + elapsed / 2)
                .checked_div(elapsed)
                .unwrap_or(0) as u32;
            fps_window_start = now;
            fps_window_frames = 0;
        }

        let uptime_ms = if sys.uptime_valid {
            sys.uptime_ms
        } else {
            now.saturating_sub(launch_ms)
        };
        let buffer_index = if double_buffered {
            ((frame as usize + 1) & 1) as usize
        } else {
            0
        };
        let yoffset = buffer_index * height as usize;
        let mut gfx = Gfx::new(
            unsafe { base.add(buffer_index * height as usize * line) },
            line,
            width,
            height,
        );
        draw_frame(
            &mut gfx,
            &l,
            &state,
            &info,
            &sys,
            &input,
            uptime_ms,
            fps,
            frame,
            flips + 1,
            yoffset,
        );

        var.yoffset = yoffset as u32;
        let ret = ioctl(
            fd,
            FBIOPAN_DISPLAY,
            &mut var as *mut fb_var_screeninfo as usize,
        );
        if ret != 0 {
            fail("FBIOPAN_DISPLAY", ret);
        }
        flips += 1;
        frame += 1;
        fps_window_frames = fps_window_frames.saturating_add(1);

        if smoke {
            sleep_ms(8);
        } else {
            sleep_ms(FRAME_DELAY_MS);
        }
    }

    let elapsed = now_ms().saturating_sub(launch_ms);
    if smoke {
        write_mode_line(&info, "smoke");
        if double_buffered {
            write_str("fb-paint: double-buffered, 2 frames, flipped to yoffset ");
            write_dec(height as usize);
            write_str("\n");
        }
        write_str("fb-paint: rendered pages=4 frames=");
        write_dec(frame as usize);
        write_str(" flips=");
        write_dec(flips as usize);
        write_str(" elapsed=");
        write_dec(elapsed as usize);
        write_str("ms\n");
        write_str("fb-paint: input ");
        write_str(if input.nodes > 0 {
            "ready"
        } else {
            "unavailable"
        });
        write_str(" nodes=");
        write_dec(input.nodes);
        write_str(" events=");
        write_dec(input.events as usize);
        write_str(" clicks=");
        write_dec(input.clicks as usize);
        write_str("\n");
        write_str("fb-paint: self-test all ok\n");
        unsafe { raw_syscall(NR::ExitThread as usize, 0, 0, 0) };
        loop {
            core::hint::spin_loop();
        }
    }

    // Leave a calm final dashboard painted on the scanout when the user quits.
    state = AppState::new();
    let yoffset = 0usize;
    let mut final_gfx = Gfx::new(base, line, width, height);
    let uptime_ms = if sys.uptime_valid {
        sys.uptime_ms
    } else {
        now_ms().saturating_sub(launch_ms)
    };
    draw_frame(
        &mut final_gfx,
        &l,
        &state,
        &info,
        &sys,
        &input,
        uptime_ms,
        fps,
        frame,
        flips,
        yoffset,
    );
    var.yoffset = 0;
    let _ = ioctl(
        fd,
        FBIOPAN_DISPLAY,
        &mut var as *mut fb_var_screeninfo as usize,
    );

    write_str("fb-paint: interactive session ended frames=");
    write_dec(frame as usize);
    write_str(" flips=");
    write_dec(flips as usize);
    write_str(" events=");
    write_dec(input.events as usize);
    write_str(" clicks=");
    write_dec(input.clicks as usize);
    write_str("\n");
    unsafe { raw_syscall(NR::ExitThread as usize, 0, 0, 0) };
    loop {
        core::hint::spin_loop();
    }
}
