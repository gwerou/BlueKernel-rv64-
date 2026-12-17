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

//! `/bin/ext-echo` (`echo_user`): a minimal external program used to exercise
//! `fork`/`execve` from the shell. It writes its `argv[1..]` joined by single
//! spaces and a trailing newline to fd 1, so redirections and pipelines set
//! up by the parent shell are visible in its output.
//!
//! It talks to the kernel through raw `ecall`s instead of the librs CRT and
//! libc startup: a forked child is not a member of the kernel's loader
//! application group, so the ordinary `exit()` path (which drives
//! `ApplicationBeginExit`) does not apply. Keeping the image self-contained
//! also makes it a clean probe of `execve` alone.

#![no_std]
#![no_main]

use core::{arch::asm, ffi::c_char, panic::PanicInfo};

/// BlueOS `NR` indices (`kernel/header/src/lib.rs`).
const NR_EXIT_THREAD: usize = 6;
const NR_WRITE: usize = 12;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    loop {
        unsafe { raw_syscall(NR_EXIT_THREAD, 101, 0, 0) };
    }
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

fn write_all(fd: usize, buf: &[u8]) {
    let _ = unsafe { raw_syscall(NR_WRITE, fd, buf.as_ptr() as usize, buf.len()) };
}

// LLVM recognizes the NUL-scan loop below as `strlen`; with no libc linked
// the image has to provide it.
#[unsafe(no_mangle)]
unsafe extern "C" fn strlen(s: *const c_char) -> usize {
    let bytes = s.cast::<u8>();
    let mut len = 0usize;
    while unsafe { core::ptr::read_volatile(bytes.add(len)) } != 0 {
        len += 1;
    }
    len
}

fn write_c_str(fd: usize, ptr: *const c_char) {
    let mut len = 0usize;
    // SAFETY: argv entries are NUL-terminated strings placed by execve.
    let bytes = ptr.cast::<u8>();
    while unsafe { *bytes.add(len) } != 0 {
        len += 1;
    }
    let slice = unsafe { core::slice::from_raw_parts(bytes, len) };
    write_all(fd, slice);
}

core::arch::global_asm!(
    ".section .text._start",
    ".globl _start",
    "_start:",
    "ld a0, 0(sp)",   // argc
    "addi a1, sp, 8", // argv
    "call ext_echo_main",
    "1:",
    "j 1b",
);

#[unsafe(no_mangle)]
unsafe extern "C" fn ext_echo_main(argc: usize, argv: *const *const c_char) -> ! {
    write_all(2, b"ext-echo: main\n");
    for index in 1..argc {
        if index > 1 {
            write_all(1, b" ");
        }
        let arg = unsafe { *argv.add(index) };
        if !arg.is_null() {
            write_c_str(1, arg);
        }
    }
    write_all(1, b"\n");
    write_all(2, b"ext-echo: exiting\n");
    unsafe { raw_syscall(NR_EXIT_THREAD, 0, 0, 0) };
    loop {}
}
