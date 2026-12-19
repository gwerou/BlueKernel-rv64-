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

//! QEMU `virt` machine description.
//!
//! Every value here is also obtainable from the device tree QEMU passes in
//! `a1`; the literals are the fallback for entry paths that do not go through
//! `bootstrap` (the loader unit tests, for instance). The drift tests below
//! keep this description and `config.rs` from diverging while call sites are
//! migrated one at a time.

use super::config::{
    NS16550_UART0_BASE, NS16550_UART0_IRQNUM, PHYS_DRAM_BASE, PHYS_DRAM_SIZE, PLIC_BASE,
};
use crate::boards::board_desc::{BoardDesc, IntcDesc, MemRange, TimerDesc, UartDesc, UartKind};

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
/// Device-tree `timebase-frequency` of the `virt` machine.
pub const TIMEBASE_HZ: u64 = 10_000_000;
/// The single DRAM window `virt` exposes.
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
    timebase_hz: TIMEBASE_HZ,
};

// A board with no schedulable hart cannot boot. Checked here rather than in a
// test because the values are compile-time constants: `assert!` on them would
// be a constant assertion, and the failure belongs at build time anyway.
const _: () = assert!(BOARD.harts > 0);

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

    /// The literals in this module must match what the firmware actually
    /// describes. A mismatch means `config.rs` and the device tree disagree:
    /// one of them is wrong, and the boot-time `[board] dtb:` line says which
    /// fields were parsed.
    #[test]
    fn device_tree_agrees_with_the_description() {
        let Some(parsed) = crate::boards::fdt_source::get() else {
            panic!("boot did not parse a board description from the device tree");
        };

        assert_eq!(parsed.dram.len(), BOARD.dram.len(), "dram window count");
        assert_eq!(parsed.dram[0].start, BOARD.dram[0].start, "dram window");
        // The DTB reports the memory QEMU was actually started with, which
        // may be larger than the board fallback when `-m` is set.
        assert_eq!(
            crate::allocator::memory_info().total,
            parsed.dram[0].len(),
            "heap should cover the DTB DRAM window"
        );
        assert_eq!(parsed.timebase_hz, BOARD.timebase_hz, "timebase frequency");

        let from_tree = parsed.uart.expect("the tree describes a console");
        let from_board = BOARD.uart.expect("the board describes a console");
        assert_eq!(from_tree.base, from_board.base, "console base");
        assert_eq!(from_tree.irq, from_board.irq, "console interrupt");
        assert_eq!(from_tree.kind, from_board.kind, "console driver family");

        assert_eq!(parsed.timer, BOARD.timer, "timer registers");

        match (parsed.intc, BOARD.intc) {
            (IntcDesc::Plic { base: parsed_base }, IntcDesc::Plic { base: board_base }) => {
                assert_eq!(parsed_base, board_base, "PLIC base");
            }
            (IntcDesc::None, IntcDesc::None) => {}
            _ => panic!("interrupt controller kinds disagree between tree and board"),
        }

        // Windows are compared by start address, not as sets, because the two
        // descriptions deliberately disagree on size: the board covers the
        // UART and the virtio transports with one 0x1000_0000 window, and it
        // stops the PLIC window after the contexts this kernel actually uses
        // while the tree describes the whole decode range -- which QEMU sizes
        // from the hart count, so it is not a constant we can pin. What must
        // hold either way is that every device the tree names falls inside a
        // window we map, since a device outside those windows is unreachable.
        for window in parsed.mmio.iter() {
            assert!(
                BOARD
                    .mmio
                    .iter()
                    .any(|b| b.start <= window.start && window.start < b.end),
                "device at {:#x} (tree window {:#x}..{:#x}) is outside every board window",
                window.start,
                window.start,
                window.end
            );
        }
    }
}
