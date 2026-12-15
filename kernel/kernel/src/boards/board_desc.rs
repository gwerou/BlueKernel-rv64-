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

//! Where things are on a board, in one place.
//!
//! Board support is deliberately split into three layers, so that a new board
//! costs a description rather than a hunt through twenty constants:
//!
//! * **Runtime-discoverable** facts belong in [`BoardDesc`]: DRAM and MMIO
//!   windows, the console UART window and its interrupt, the interrupt
//!   controller, the timer and the hart count. On RISC-V the boot protocol
//!   hands all of this over in the device tree (the `a1` register), so a board
//!   port can fill these from the DTB instead of repeating literals.
//! * **Compile-time choices** stay in each board's `config.rs` and `BUILD.gn`:
//!   link addresses, which UART driver family to build, which peripherals to
//!   include. A device tree names a window, not a programming model.
//! * **Firmware-owned** facts never appear here. DDR training, clock trees,
//!   power sequencing and PMP locking happen before the kernel runs.
//!
//! The descriptor is plain data: no allocation, no MMIO, no side effects. That
//! matters because the frame allocator consumes it before the heap exists.

/// A half-open physical address range, `[start, end)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemRange {
    pub start: usize,
    pub end: usize,
}

impl MemRange {
    /// A placeholder used to size fixed arrays before they are filled in.
    pub const EMPTY: Self = Self { start: 0, end: 0 };

    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub const fn is_empty(&self) -> bool {
        self.start >= self.end
    }

    pub const fn contains(&self, addr: usize) -> bool {
        self.start <= addr && addr < self.end
    }
}

/// Which UART driver family a console window needs.
///
/// Both are the same register file; the variant exists because the stride
/// between registers differs, and one image has to hold both.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UartKind {
    /// 16550-compatible: one byte between registers.
    Ns16550,
    /// DesignWare APB UART: four bytes between registers.
    DwApb,
}

/// A serial console the kernel can use for its early log.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UartDesc {
    pub base: usize,
    pub irq: u32,
    pub kind: UartKind,
}

/// Interrupt controller in front of the harts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntcDesc {
    /// Platform-Level Interrupt Controller: one MMIO window, one claim path.
    Plic { base: usize },
    /// No external controller; only the per-hart local interrupts exist.
    None,
}

/// Per-hart timer, as reached through MMIO.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimerDesc {
    /// CLINT or ACLINT MTIMER: `mtime` readable, `mtimecmp` writable.
    ///
    /// `msip` is the block of per-hart software-interrupt registers, when the
    /// machine has one the kernel writes directly. A CLINT puts it at its own
    /// base; an ACLINT describes it as a separate device, so it cannot be
    /// derived from the MTIMER address.
    Clint {
        mtime: usize,
        mtimecmp: usize,
        msip: Option<usize>,
    },
    /// No MMIO timer: the hart has to be given one by firmware (e.g. `Sstc`).
    None,
}

/// Everything the kernel needs to know about memory and built-in devices.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BoardDesc {
    /// Usable DRAM, in the physical address space.
    pub dram: &'static [MemRange],
    /// Device windows the kernel maps as MMIO.
    pub mmio: &'static [MemRange],
    /// Console UART, if the board has one the kernel drives directly.
    pub uart: Option<UartDesc>,
    pub intc: IntcDesc,
    pub timer: TimerDesc,
    /// Harts the kernel may schedule on.
    pub harts: usize,
    /// Frequency of the timer counter, in Hz.
    pub timebase_hz: u64,
}

impl BoardDesc {
    /// Whether `addr` lands in a device window rather than in DRAM.
    pub fn is_mmio(&self, addr: usize) -> bool {
        self.mmio.iter().any(|r| r.contains(addr))
    }

    /// The DRAM range holding `addr`, if any.
    pub fn dram_range_of(&self, addr: usize) -> Option<MemRange> {
        self.dram.iter().copied().find(|r| r.contains(addr))
    }
}
