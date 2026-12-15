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

// A RISC-V timer is a hardware component, often memory-mapped, that provides
// timekeeping for the system, typically using the mtime register to count clock
// cycles and trigger interrupts (MTI) for tasks like operating system
// scheduling or precise event timing, enabling features like pulse-width
// modulation (PWM) or interval measurement by comparing mtime with a
// mtimecompare register.
pub trait RiscvTimer {
    /// Address of `mtime`. A method rather than a constant, because a board
    /// that learns its layout from firmware description only knows the address
    /// once that description has been parsed.
    fn mtime_ptr() -> usize;

    /// Address of hart 0's `mtimecmp`; the registers of the other harts follow
    /// it at 8-byte strides.
    fn mtimecmp_base_ptr() -> usize;

    fn get_mtime() -> u64 {
        unsafe { core::ptr::read_volatile(Self::mtime_ptr() as *const u64) }
    }

    fn set_mtimecmp(hart: usize, deadline: u64) {
        let ptr = (Self::mtimecmp_base_ptr() + hart * 8) as *mut u64;
        unsafe { ptr.write_volatile(deadline) };
    }

    fn stop(hart: usize) {
        Self::set_mtimecmp(hart, u64::MAX)
    }
}
