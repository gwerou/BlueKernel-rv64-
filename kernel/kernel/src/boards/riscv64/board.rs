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

//! Fallback machine description for the generic RISC-V 64 image.
//!
//! The kernel gets the real machine layout from the device tree passed in
//! `a1`. Every value here is the fallback for entry paths that do not go
//! through `bootstrap` (the loader unit tests, for instance), and mirrors the
//! common `virt` platform layout. The drift tests below keep this description
//! and `config.rs` in sync; a machine whose DTB describes a different layout
//! still boots because `fdt_source` overrides the runtime addresses at boot.

use super::config::{
    NS16550_UART0_BASE, NS16550_UART0_IRQNUM, PHYS_DRAM_BASE, PHYS_DRAM_SIZE, PLIC_BASE,
};
use crate::boards::board_desc::{
    BoardDesc, Bootargs, HartIds, IntcDesc, MemRange, TimerDesc, UartDesc, UartKind,
};

/// CLINT base: per-hart timer and software-interrupt registers.
pub const CLINT_BASE: usize = 0x0200_0000;
/// `mtime`: the shared counter, read-only from software's point of view.
pub const CLINT_MTIME: usize = 0x0200_bff8;
/// `mtimecmp`: the per-hart compare register the kernel programs.
pub const CLINT_MTIMECMP: usize = 0x0200_4000;
/// UART0 followed by the virtio-mmio transports.
const UART_AND_VIRTIO_END: usize = 0x1000_9000;
/// PLIC window, sized for the full hart/context range.
const PLIC_END: usize = 0x0c21_0000;
/// Device-tree `timebase-frequency` of the common `virt` fallback machine.
pub const TIMEBASE_HZ: u64 = 10_000_000;
/// The single DRAM window of the `virt` fallback machine.
const DRAM_WINDOWS: &[MemRange] = &[MemRange::new(
    PHYS_DRAM_BASE,
    PHYS_DRAM_BASE + PHYS_DRAM_SIZE,
)];

pub const BOARD: BoardDesc = BoardDesc {
    dram: DRAM_WINDOWS,
    mmio: &[
        MemRange::new(CLINT_BASE, 0x0201_0000),
        MemRange::new(PLIC_BASE, PLIC_END),
        MemRange::new(NS16550_UART0_BASE as usize, UART_AND_VIRTIO_END),
    ],
    uart: Some(UartDesc {
        base: NS16550_UART0_BASE as usize,
        irq: 10,
        kind: UartKind::Ns16550,
    }),
    intc: IntcDesc::Plic { base: PLIC_BASE },
    timer: TimerDesc::Clint {
        mtime: CLINT_MTIME,
        mtimecmp: CLINT_MTIMECMP,
        msip: Some(CLINT_BASE),
    },
    harts: blueos_kconfig::CONFIG_NUM_CORES as usize,
    hart_ids: HartIds::identity(blueos_kconfig::CONFIG_NUM_CORES as usize),
    timebase_hz: TIMEBASE_HZ,
    bootargs: Bootargs::EMPTY,
};

// A board with no schedulable hart cannot boot. Checked here rather than in a
// test because the values are compile-time constants: `assert!` on them would
// be a constant assertion, and the failure belongs at build time anyway.
const _: () = assert!(BOARD.harts > 0);
const _: () = assert!(BOARD.hart_ids.len() == BOARD.harts);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::{memory_bank::MemoryBank, PhysicalAddress};
    // The kernel test image runs its own harness, so `#[test]` has to be this
    // attribute: the builtin one pulls libtest and std into a `#![no_std]`
    // crate and collides with its `panic_handler`.
    use blueos_test_macro::test;

    fn raw(address: &PhysicalAddress) -> usize {
        address.into_raw()
    }

    #[test]
    fn dram_matches_board_config() {
        assert_eq!(BOARD.dram.len(), 1, "virt exposes a single DRAM window");
        assert_eq!(BOARD.dram[0].start, PHYS_DRAM_BASE);
        assert_eq!(BOARD.dram[0].end, PHYS_DRAM_BASE + PHYS_DRAM_SIZE);
    }

    /// Every MMIO bank declared for the frame allocator must also be described
    /// here, and nothing else may be: `BoardDesc` must not invent device
    /// windows the kernel never maps.
    #[test]
    fn mmio_windows_match_board_config() {
        let mut declared = 0;
        for bank in super::super::config::MEMORY_BANKS {
            let MemoryBank::MMIO((start, end)) = bank else {
                continue;
            };
            declared += 1;
            let (start, end) = (raw(start), raw(end));
            assert!(
                BOARD.mmio.iter().any(|r| r.start == start && r.end == end),
                "MMIO bank {start:#x}..{end:#x} is missing from BoardDesc"
            );
        }
        assert_eq!(
            BOARD.mmio.len(),
            declared,
            "BoardDesc describes an MMIO window the board does not declare"
        );
    }

    #[test]
    fn console_matches_board_config() {
        let uart = BOARD.uart.expect("virt has a console UART");
        assert_eq!(uart.base, NS16550_UART0_BASE as usize);
        assert_eq!(uart.irq as usize, usize::from(NS16550_UART0_IRQNUM));
        assert_eq!(uart.kind, UartKind::Ns16550);
    }

    #[test]
    fn interrupt_controller_and_timer_sit_in_mmio() {
        let IntcDesc::Plic { base } = BOARD.intc else {
            panic!("virt drives its external interrupts through a PLIC");
        };
        assert!(BOARD.is_mmio(base), "PLIC base {base:#x} is not mapped");

        let TimerDesc::Clint {
            mtime,
            mtimecmp,
            msip,
        } = BOARD.timer
        else {
            panic!("virt exposes a CLINT");
        };
        assert!(BOARD.is_mmio(mtime), "mtime {mtime:#x} is not mapped");
        assert!(
            BOARD.is_mmio(mtimecmp),
            "mtimecmp {mtimecmp:#x} is not mapped"
        );
        // The IPI registers are part of the same CLINT window, so a kernel that
        // maps the timer can also reach `msip`.
        let msip = msip.expect("virt exposes software-interrupt registers");
        assert!(BOARD.is_mmio(msip), "msip {msip:#x} is not mapped");
    }

    #[test]
    fn dram_lookup_rejects_mmio() {
        assert_eq!(BOARD.dram_range_of(PHYS_DRAM_BASE), Some(BOARD.dram[0]));
        assert_eq!(BOARD.dram_range_of(PLIC_BASE), None);
    }
}

#[cfg(test)]
mod device_tree_tests {
    use super::*;
    use blueos_test_macro::test;

    /// The generic RV64 image boots from whatever the firmware describes in
    /// `a1`; the real machine is not required to match the `virt` fallback.
    /// Check the properties boot depends on instead of pinning QEMU values.
    #[test]
    fn device_tree_describes_a_usable_machine() {
        let Some(parsed) = crate::boards::fdt_source::get() else {
            panic!("boot did not parse a board description from the device tree");
        };

        let dram = parsed
            .dram
            .iter()
            .find(|range| range.contains(PHYS_DRAM_BASE))
            .expect("DTB DRAM must cover the kernel load address");
        let page_aligned_len = (dram.end & !(4096 - 1)) - dram.start;
        assert_eq!(
            crate::allocator::memory_info().total,
            page_aligned_len,
            "heap should cover the DTB DRAM window"
        );
        assert!(parsed.timebase_hz > 0, "DTB must report a timer frequency");
        assert!(parsed.harts > 0, "DTB must describe at least one hart");
        assert_eq!(
            parsed.harts,
            parsed.hart_ids.len(),
            "parsed enabled harts and their id table must agree"
        );
        for cpu in 0..parsed.harts {
            let hart = parsed
                .hart_id_of(cpu)
                .expect("every enabled hart needs a physical id");
            assert_eq!(parsed.hart_index(hart), Some(cpu));
        }
        assert!(
            parsed.uart.is_some(),
            "DTB must describe a console for the kernel log"
        );
        assert!(
            matches!(parsed.timer, TimerDesc::Clint { .. }),
            "DTB must describe a CLINT/ACLINT timer"
        );
    }
}
