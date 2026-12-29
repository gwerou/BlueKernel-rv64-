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

//! `poweroff`, `reboot` and `halt`: the three ways a person ends a session.
//!
//! They are one handler because they differ only in the command word they send
//! to `reboot(2)`. The shell does not need to know what the kernel does with
//! it: on a machine with a finisher the next thing on this console is the
//! emulator going away, and on one without, the trap that reports it.

use blueos_header::reboot::{HALT, POWER_OFF, RESTART};
use blueos_header::syscalls::NR;
use core::arch::asm;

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

/// Send one command word and say what came back. Only a refusal returns.
fn end(command: i32, doing: &str) -> Result<(), String> {
    println!("{doing}");
    let answer = unsafe { raw_syscall(NR::Reboot as usize, command as usize, 0, 0) } as isize;
    Err(format!("{doing} refused: {answer}"))
}

/// `poweroff`: cut power, or exit the emulator.
pub fn power_off(_args: &[&str]) -> Result<(), String> {
    end(POWER_OFF, "power off")
}

/// `reboot`: start the machine over.
pub fn restart(_args: &[&str]) -> Result<(), String> {
    end(RESTART, "restarting")
}

/// `halt`: stop scheduling, leave the machine powered.
pub fn halt(_args: &[&str]) -> Result<(), String> {
    end(HALT, "halting")
}
