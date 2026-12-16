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

//! `exec_launcher` — a one-shot userspace program whose sole purpose is to
//! exercise the `execve` syscall end-to-end.
//!
//! The kernel cold-starts this binary as pid 1 (see `boot::init_user_app`).
//! On entry it issues `execve("/fat/exec_app.elf", ["exec_app"], NULL)` from
//! EL0. On success the syscall never returns: `execve_impl` rebuilds the
//! address space from `/fat/exec_app.elf` and overwrites this thread's saved
//! context so the syscall-return path erets straight into `exec_app`'s
//! `_start`. `exec_app` then computes its result and exits via `ExitThread`.
//!
//! A volume that carries the shell instead (`/fat/shell.elf`) is booted by the
//! same launcher: the first `execve` fails with `ENOENT` and the second one
//! replaces pid 1 with the shell, which then runs on an ordinary user process
//! with `/dev/console` as fds 0/1/2. That is what makes `fork`/`execve` work
//! from the shell prompt.
//!
//! Reaching the spin loop below means every `execve` returned a negative errno
//! — the failure is observable as the absence of the payload's log rather than
//! an opaque fault.

#![no_main]
#![no_std]

use blueos_header::syscalls::NR::Execve;
use blueos_scal::bk_syscall;
use core::ptr::addr_of;

// All execve arguments live in static storage so their addresses are stable
// for the kernel to read from this (the old) address space before the swap.
// The paths and `argv[0]`s are NUL-terminated C strings; `ARGV` is a
// NULL-terminated array of `char *` (repointed at each attempt); `envp` is
// passed as NULL.
#[used]
static APP_PATH: [u8; 18] = *b"/fat/exec_app.elf\0";
#[used]
static APP_ARGV0: [u8; 9] = *b"exec_app\0";
#[used]
static SHELL_PATH: [u8; 15] = *b"/fat/shell.elf\0";
#[used]
static SHELL_ARGV0: [u8; 6] = *b"shell\0";
#[used]
static mut ARGV: [*const u8; 2] = [core::ptr::null(); 2];

/// Ask the kernel to replace this image with `path`, returning only when the
/// syscall fails (a successful `execve` never comes back).
///
/// # Safety
/// `path` and `argv0` must be NUL-terminated strings in static storage with
/// addresses that stay valid until `Execve` swaps the address space.
unsafe fn try_exec(path: *const u8, argv0: *const u8) {
    // SAFETY: `_start` runs once on the single initial thread before any other
    // code in this image, so the `static mut ARGV` write has no concurrent
    // accessor. `ARGV` is NUL-terminated (`[ptr, null]`) and the syscall only
    // reads it.
    unsafe {
        ARGV[0] = argv0;
        bk_syscall!(
            Execve,
            path as usize,
            addr_of!(ARGV) as usize,
            core::ptr::null::<*const u8>() as usize
        );
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // SAFETY: both paths and `argv[0]`s are NUL-terminated statics, and the
    // launch frame is the single initial thread of a freshly loaded image.
    unsafe {
        try_exec(
            addr_of!(APP_PATH) as *const u8,
            addr_of!(APP_ARGV0) as *const u8,
        );
        try_exec(
            addr_of!(SHELL_PATH) as *const u8,
            addr_of!(SHELL_ARGV0) as *const u8,
        );
    }
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
