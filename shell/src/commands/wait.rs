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

//! `wait [pid]`: reap child processes and report how they exited.

use blueos_header::syscalls::NR::Wait4;
use blueos_scal::bk_syscall;
use core::ffi::c_int;

/// `ECHILD` from the wait4 syscall: no (more) children to reap.
const ECHILD: isize = 10;

/// Decode the kernel's POSIX wait status word: low 7 bits nonzero means
/// death by that signal, otherwise bits 8..15 hold the exit code.
fn describe(status: c_int) -> String {
    let signo = status & 0x7f;
    if signo != 0 {
        format!("terminated by signal {}", signo)
    } else {
        format!("exited with status {}", (status >> 8) & 0xff)
    }
}

/// Issue `wait4` with a freshly touched status slot so the stack page holding
/// it is private (COW) before the kernel writes through it.
fn wait4(pid: c_int, options: c_int) -> Result<(c_int, c_int), isize> {
    let mut status: c_int = 0;
    unsafe { core::ptr::write_volatile(&mut status, 0) };
    let waited = unsafe {
        bk_syscall!(
            Wait4,
            pid as usize,
            (&mut status as *mut c_int) as usize,
            options as usize,
            0usize
        )
    } as isize;
    if waited < 0 {
        Err(-waited)
    } else {
        Ok((waited as c_int, status))
    }
}

pub fn command(args: &[&str]) -> Result<(), String> {
    if args.len() > 1 {
        return Err("usage: wait [pid]".to_string());
    }
    if let Some(arg) = args.first() {
        let pid: c_int = arg
            .parse()
            .map_err(|_| format!("wait: invalid pid '{}'", arg))?;
        if pid <= 0 {
            return Err("wait: pid must be positive".to_string());
        }
        return match wait4(pid, 0) {
            Ok((reaped, status)) => {
                println!("{}: {}", reaped, describe(status));
                Ok(())
            }
            Err(errno) => Err(format!("wait: error {}", errno)),
        };
    }
    // No operand: reap every child, printing each as it finishes. `ECHILD`
    // is the normal end of the loop once nothing is left to wait for.
    loop {
        match wait4(-1, 0) {
            Ok((reaped, status)) => println!("{}: {}", reaped, describe(status)),
            Err(errno) if errno == ECHILD => return Ok(()),
            Err(errno) => return Err(format!("wait: error {}", errno)),
        }
    }
}
