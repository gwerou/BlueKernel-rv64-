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

//! `/bin/ext-echo` (`echo_user`): a minimal external program used to exercise `fork`/`execve`
//! from the shell. It writes its `argv[1..]` joined by single spaces and a
//! trailing newline to fd 1, so redirections and pipelines set up by the
//! parent shell are visible in its output.

#![no_main]

extern crate librs;

use blueos_header::syscalls::NR::ExitThread;
use blueos_scal::bk_syscall;
use core::ffi::{c_char, c_int, CStr};

fn write_all(fd: c_int, buf: &[u8]) {
    let _ = librs::unistd::write(fd, buf.as_ptr(), buf.len());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn main(
    argc: c_int,
    argv: *const *const c_char,
    _envp: *const *const c_char,
) -> c_int {
    let marker = b"ext-echo: main\n";
    let _ = librs::unistd::write(2, marker.as_ptr(), marker.len());
    for index in 1..argc {
        if index > 1 {
            write_all(1, b" ");
        }
        let arg = unsafe { *argv.add(index as usize) };
        if !arg.is_null() {
            let bytes = unsafe { CStr::from_ptr(arg) }.to_bytes();
            write_all(1, bytes);
        }
    }
    write_all(1, b"\n");
    let done = b"ext-echo: exiting\n";
    let _ = librs::unistd::write(2, done.as_ptr(), done.len());
    // Leave through ExitThread rather than returning into the librs exit
    // path: `ApplicationBeginExit` only knows threads of the kernel's
    // loader-owned application group, and a forked child is not a member.
    unsafe {
        let _ = bk_syscall!(ExitThread, 0usize);
    }
    unreachable!()
}
