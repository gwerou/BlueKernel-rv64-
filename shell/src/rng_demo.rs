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

//! `/bin/rng-demo`: prove a user program can reach the kernel's entropy.
//!
//! `std` seeds its hash maps from `getrandom` and an engine seeds its PRNG from
//! it, so "a user program can ask the kernel for random bytes" is a
//! prerequisite for running either inside an ELF. The demo draws two 16-byte
//! blocks, compares them (a stuck source repeats itself), then asks for 100
//! bytes — more than one kernel staging chunk — and checks that a non-zero
//! flag is refused.
//!
//! Like `ext-echo` it uses raw `ecall`s and no CRT: it is forked from the
//! shell's own binary, so the kernel-application exit path does not apply.

#![no_std]
#![no_main]

use blueos_header::syscalls::NR;
use core::{arch::asm, panic::PanicInfo};

const NR_EXIT_THREAD: usize = NR::ExitThread as usize;
const NR_GET_RANDOM: usize = NR::GetRandom as usize;
const NR_WRITE: usize = NR::Write as usize;

const EINVAL: isize = 22;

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

fn getrandom(buf: &mut [u8], flags: usize) -> isize {
    unsafe { raw_syscall(NR_GET_RANDOM, buf.as_mut_ptr() as usize, buf.len(), flags) as isize }
}

fn hex(value: u8) -> u8 {
    match value {
        0..=9 => b'0' + value,
        _ => b'a' + (value - 10),
    }
}

fn print_draw(label: &[u8], bytes: &[u8]) {
    let mut line = [0u8; 128];
    let mut at = 0usize;
    for &b in label {
        line[at] = b;
        at += 1;
    }
    for &b in bytes {
        line[at] = hex(b >> 4);
        line[at + 1] = hex(b & 0xf);
        at += 2;
    }
    line[at] = b'\n';
    write_all(1, &line[..at + 1]);
}

// LLVM may lower the loops below to `strlen`; keep the symbol available.
#[unsafe(no_mangle)]
unsafe extern "C" fn strlen(_s: *const core::ffi::c_char) -> usize {
    0
}

core::arch::global_asm!(
    ".section .text._start",
    ".globl _start",
    "_start:",
    "call rng_demo_main",
    "1:",
    "j 1b",
);

#[unsafe(no_mangle)]
unsafe extern "C" fn rng_demo_main() -> ! {
    let mut first = [0u8; 16];
    let mut second = [0u8; 16];
    if getrandom(&mut first, 0) != first.len() as isize {
        write_all(1, b"rng-demo: getrandom failed\n");
        unsafe { raw_syscall(NR_EXIT_THREAD, 1, 0, 0) };
    }
    if getrandom(&mut second, 0) != second.len() as isize {
        write_all(1, b"rng-demo: getrandom failed\n");
        unsafe { raw_syscall(NR_EXIT_THREAD, 1, 0, 0) };
    }
    print_draw(b"rng-demo: draw A ", &first);
    print_draw(b"rng-demo: draw B ", &second);
    if first == second {
        write_all(1, b"rng-demo: repeated draw\n");
        unsafe { raw_syscall(NR_EXIT_THREAD, 1, 0, 0) };
    }
    if first == [0u8; 16] && second == [0u8; 16] {
        write_all(1, b"rng-demo: zero filled\n");
        unsafe { raw_syscall(NR_EXIT_THREAD, 1, 0, 0) };
    }

    let mut bulk = [0u8; 100];
    if getrandom(&mut bulk, 0) != bulk.len() as isize {
        write_all(1, b"rng-demo: bulk failed\n");
        unsafe { raw_syscall(NR_EXIT_THREAD, 1, 0, 0) };
    }
    write_all(1, b"rng-demo: bulk 100 bytes ok\n");

    let mut probe = [0u8; 8];
    if getrandom(&mut probe, 1) != -EINVAL {
        write_all(1, b"rng-demo: bad flags accepted\n");
        unsafe { raw_syscall(NR_EXIT_THREAD, 1, 0, 0) };
    }
    write_all(1, b"rng-demo: bad flags rejected\n");

    unsafe { raw_syscall(NR_EXIT_THREAD, 0, 0, 0) };
    loop {}
}
