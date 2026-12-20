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

/// Maximum number of harts the boot path can keep a per-hart mapping for.
///
/// This is a storage capacity, not a configured CPU count. On RV64 the active
/// harts and their `mhartid` values come from the boot DTB at runtime; the
/// capacity matches the 32 boot-stack slots reserved by the RV64 linker
/// script (`.stack` = 512 KiB, 16 KiB per hart).
pub const MAX_HARTS: usize = 32;

/// Mapping from physical hart ids (`mhartid`) to logical CPU indexes.
///
/// Per-CPU scheduler and IRQ tables are indexed by the dense logical index,
/// while timers, PLIC contexts and IPI registers need the physical hart id.
/// Keeping both sides in one small inline table decouples the kernel from
/// assuming that every hart id is an enabled, contiguous `0..N` range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HartIds {
    ids: [usize; MAX_HARTS],
    len: usize,
}

impl HartIds {
    pub const EMPTY: Self = Self {
        ids: [0; MAX_HARTS],
        len: 0,
    };

    /// Identity mapping for firmware paths without a usable device tree.
    pub const fn identity(count: usize) -> Self {
        let mut ids = [0; MAX_HARTS];
        let len = if count < MAX_HARTS { count } else { MAX_HARTS };
        let mut i = 0;
        while i < len {
            ids[i] = i;
            i += 1;
        }
        Self { ids, len }
    }

    /// Append a physical hart id, ignoring duplicates, out-of-capacity ids
    /// still fit the array; callers check `len()` and `index_of`.
    pub fn push(&mut self, hart_id: usize) -> bool {
        if self.len >= MAX_HARTS || self.index_of(hart_id).is_some() {
            return false;
        }
        self.ids[self.len] = hart_id;
        self.len += 1;
        true
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, cpu_index: usize) -> Option<usize> {
        (cpu_index < self.len).then_some(self.ids[cpu_index])
    }

    pub fn index_of(&self, hart_id: usize) -> Option<usize> {
        self.ids[..self.len].iter().position(|&id| id == hart_id)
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

/// Capacity of the inline kernel command line copied from `/chosen/bootargs`.
pub const BOOTARGS_MAX: usize = 256;

/// Kernel command line carried by the device tree.
///
/// The storage is inline (plain data, no allocation) so a [`BoardDesc`] value
/// stays `Copy` and can be consumed before the heap exists. Truncation keeps
/// UTF-8 boundaries intact.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Bootargs {
    bytes: [u8; BOOTARGS_MAX],
    len: usize,
}

impl Bootargs {
    pub const EMPTY: Self = Self {
        bytes: [0; BOOTARGS_MAX],
        len: 0,
    };

    pub fn new(bootargs: &str) -> Self {
        let bytes = bootargs.as_bytes();
        let mut len = bytes.len().min(BOOTARGS_MAX);
        while len > 0 && !bootargs.is_char_boundary(len) {
            len -= 1;
        }
        let mut buf = [0u8; BOOTARGS_MAX];
        buf[..len].copy_from_slice(&bytes[..len]);
        Self { bytes: buf, len }
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

impl core::fmt::Debug for Bootargs {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("Bootargs").field(&self.as_str()).finish()
    }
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
    /// Enabled harts the kernel may schedule on.
    pub harts: usize,
    /// Physical hart id for each logical CPU index, in boot order.
    pub hart_ids: HartIds,
    /// Frequency of the timer counter, in Hz.
    pub timebase_hz: u64,
    /// Kernel command line handed over by firmware, if any.
    pub bootargs: Bootargs,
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

    /// Total DRAM bytes across every window described by the board.
    pub fn total_dram(&self) -> usize {
        self.dram
            .iter()
            .fold(0usize, |total, range| total.saturating_add(range.len()))
    }

    /// The kernel command line as a string, empty when firmware gave none.
    pub fn bootargs(&self) -> &str {
        self.bootargs.as_str()
    }

    /// Logical CPU index for a physical hart id.
    pub fn hart_index(&self, hart_id: usize) -> Option<usize> {
        self.hart_ids.index_of(hart_id)
    }

    /// Physical hart id for a logical CPU index.
    pub fn hart_id_of(&self, cpu_index: usize) -> Option<usize> {
        self.hart_ids.get(cpu_index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;
    use blueos_test_macro::test;

    #[test]
    fn bootargs_preserve_short_command_lines() {
        let args = Bootargs::new("console=ttyS0 root=/dev/vda rw");
        assert_eq!(args.as_str(), "console=ttyS0 root=/dev/vda rw");
        assert_eq!(Bootargs::EMPTY.as_str(), "");
    }

    #[test]
    fn bootargs_truncate_on_utf8_boundary() {
        let mut text = String::new();
        for _ in 0..(BOOTARGS_MAX / 3 + 2) {
            text.push('中');
        }
        let args = Bootargs::new(&text);
        assert_eq!(args.as_str().len(), (BOOTARGS_MAX / 3) * 3);
        assert!(text.starts_with(args.as_str()));
        assert!(core::str::from_utf8(args.as_str().as_bytes()).is_ok());
    }

    #[test]
    fn hart_ids_support_identity_and_sparse_mappings() {
        let identity = HartIds::identity(4);
        assert_eq!(identity.len(), 4);
        assert_eq!(identity.index_of(2), Some(2));
        assert_eq!(identity.get(3), Some(3));
        assert_eq!(identity.index_of(4), None);

        let mut sparse = HartIds::EMPTY;
        assert!(sparse.push(5));
        assert!(sparse.push(1));
        assert!(!sparse.push(5), "duplicate hart ids must be ignored");
        assert_eq!(sparse.len(), 2);
        assert_eq!(sparse.index_of(5), Some(0));
        assert_eq!(sparse.get(1), Some(1));

        let mut full = HartIds::identity(MAX_HARTS);
        assert!(!full.push(MAX_HARTS));
    }
}
