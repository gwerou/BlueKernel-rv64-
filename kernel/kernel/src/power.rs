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

//! Ending the running system.
//!
//! Every other operation returns to somebody. Power and restart end the
//! machine, so the question is not what to return but what to poke: a kernel
//! that runs in M-mode with no `bios` under it has no supervisor to ask, and
//! RISC-V's answer for a machine that owns itself is the finisher the board
//! already carries — QEMU `virt` places `sifive,test` at `0x0010_0000`, which
//! is what OpenSBI itself writes to.
//!
//! That window is inside the 1 GiB block the CLINT already maps as device
//! memory, so the write needs no extra mapping and no extra bank. On a board
//! without a finisher at that address the store faults, and the trap handler
//! reports it; nothing is silently rebooted because a machine that cannot be
//! reset should say so rather than lie about it.

/// One of the ways the system can stop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// Start the machine over, which is a reset rather than a power cycle.
    Restart,
    /// Cut power: on a machine that has no power supply to cut, this exits the
    /// emulator, which is the same observable event.
    PowerOff,
    /// Stop scheduling and spin, leaving the machine powered.
    Halt,
}

impl Action {
    /// The word a log line carries.
    pub fn name(self) -> &'static str {
        match self {
            Action::Restart => "restart",
            Action::PowerOff => "power off",
            Action::Halt => "halt",
        }
    }
}

/// Where the board's finisher lives, if it has one.
#[cfg(target_arch = "riscv64")]
pub const FINISHER: usize = 0x0010_0000;

/// What the finisher is told: pass exits the machine, reset starts it over.
#[cfg(target_arch = "riscv64")]
const FINISHER_PASS: u32 = 0x5555;
#[cfg(target_arch = "riscv64")]
const FINISHER_RESET: u32 = 0x7777;

/// Stop the system. Control does not come back.
pub fn reset(action: Action) -> ! {
    #[cfg(target_arch = "riscv64")]
    {
        // `Halt` has no finisher word: it is the one command that must leave
        // the machine exactly as it is, so it only stops taking interrupts.
        if action != Action::Halt {
            let magic = if action == Action::Restart {
                FINISHER_RESET
            } else {
                FINISHER_PASS
            };
            let address = crate::mm::kernel_phys_to_virt(crate::mm::PhysicalAddress::new(FINISHER))
                .into_raw() as *mut u32;
            // SAFETY: the finisher is a device register inside a mapped
            // device window; it takes one aligned 32-bit word.
            unsafe { core::ptr::write_volatile(address, magic) };
        }
    }
    // On an architecture with no finisher the command has nowhere to go; the
    // halt below is the whole of what this kernel can do about it.
    #[cfg(not(target_arch = "riscv64"))]
    let _ = action;
    // A finisher that did not exist, or a halt: no further work is scheduled.
    loop {
        #[cfg(target_arch = "riscv64")]
        // SAFETY: `wfi` only waits for an interrupt; the loop above makes the
        // wait the whole of what this hart does from here on.
        unsafe {
            core::arch::asm!("wfi", options(nomem, nostack));
        }
        #[cfg(not(target_arch = "riscv64"))]
        core::hint::spin_loop();
    }
}
