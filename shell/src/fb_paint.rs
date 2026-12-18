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

//! `/bin/fb-paint` (`fb_paint_user`): the smallest standalone ELF that draws.
//!
//! It opens `/dev/fb0`, asks the driver for its geometry (`FBIOGET_*`), maps
//! the scanout with `MAP_SHARED`, paints colour bars into it and asks for the
//! frame to be shown with `FBIOPAN_DISPLAY`. When the driver reports room for
//! two frames it draws the second one into the back buffer and flips to it
//! with `yoffset`, which is the double-buffer path a toolkit uses. Every step
//! is the user-facing path a real toolkit would take — no kernel-app helper,
//! no `rsrt`, no `/fat`, and no shell builtin.
//!
//! Like `ext-echo` it talks to the kernel with raw `ecall`s and exits with
//! `ExitThread`: the shell `fork`s it, so it is not a member of the kernel's
//! loader application group and the ordinary `exit()` path does not apply.

#![no_std]
#![no_main]

use blueos_header::syscalls::NR;
use core::{arch::asm, ffi::c_char, panic::PanicInfo};
use libc::{
    c_ulong, fb_fix_screeninfo, fb_var_screeninfo, FBIOGET_FSCREENINFO, FBIOGET_VSCREENINFO,
    FBIOPAN_DISPLAY,
};

/// `open(2)` flags: this program only ever opens the scanout read-write.
const O_RDWR: usize = 2;
/// `mmap(2)` protection bits.
const PROT_READ: usize = 1;
const PROT_WRITE: usize = 2;
/// `mmap(2)` flags: a private copy of a scanout would draw nowhere.
const MAP_SHARED: usize = 1;
const PAGE: usize = 4096;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    unsafe { raw_syscall(NR::ExitThread as usize, 101, 0, 0) };
    loop {}
}

// LLVM recognizes the NUL-scan loop below as `strlen`; with no libc linked the
// image has to provide it.
// The image links no libc, and the compiler lowers struct initialization and
// buffer fills to these. They have to exist here or the link fails.
#[unsafe(no_mangle)]
unsafe extern "C" fn memset(dst: *mut u8, value: core::ffi::c_int, len: usize) -> *mut u8 {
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

/// Paint one frame: colour bars inside a white border.
fn paint_frame(base: *mut u32, line: usize, width: usize, height: usize, bars: &[u32; 8]) {
    for y in 0..height {
        let row = unsafe { base.add(y * line) };
        for x in 0..width {
            let pixel = if x < 4 || y < 4 || x + 4 >= width || y + 4 >= height {
                0xffff_ffff
            } else {
                bars[(x * bars.len()) / width]
            };
            unsafe { row.add(x).write_volatile(pixel) };
        }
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

    // The driver stacks two frames when it can: `yres_virtual` is twice
    // `yres` and `yoffset = height` selects the second one.
    let double_buffered = (var.yres_virtual as usize) >= height * 2;

    // Colour bars with a white frame: enough that a wrong stride, a wrong
    // pitch or a stale scanout is obvious on the glass.
    let line = pitch(&fix, width);
    let bars = [
        0xffff_ffffu32, // white
        0xffff_ff00,    // yellow
        0xff00_ffff,    // cyan
        0xff00_ff00,    // green
        0xffff_00ff,    // magenta
        0xffff_0000,    // red
        0xff00_00ff,    // blue
        0xff00_0000,    // black
    ];
    paint_frame(base, line, width, height, &bars);

    var.yoffset = 0;
    let ret = ioctl(
        fd,
        FBIOPAN_DISPLAY,
        &mut var as *mut fb_var_screeninfo as usize,
    );
    if ret != 0 {
        fail("FBIOPAN_DISPLAY", ret);
    }

    if double_buffered {
        // Draw into the frame that is not on the glass (reversed bars, so a
        // flip is visibly different), then flip the scanout to it.
        let mut flipped = bars;
        flipped.reverse();
        paint_frame(
            unsafe { base.add(height * line) },
            line,
            width,
            height,
            &flipped,
        );
        var.yoffset = height as u32;
        let ret = ioctl(
            fd,
            FBIOPAN_DISPLAY,
            &mut var as *mut fb_var_screeninfo as usize,
        );
        if ret != 0 {
            fail("FBIOPAN_DISPLAY(yoffset)", ret);
        }
    }

    write_str("fb-paint: ");
    write_dec(width);
    write_str("x");
    write_dec(height);
    write_str(" ");
    write_dec(bpp);
    write_str("bpp ");
    write_dec(smem_len);
    write_str(" bytes mapped, bars painted, frame panned\n");
    if double_buffered {
        write_str("fb-paint: double-buffered, 2 frames, flipped to yoffset ");
        write_dec(height);
        write_str("\n");
    }
    unsafe { raw_syscall(NR::ExitThread as usize, 0, 0, 0) };
    loop {}
}
