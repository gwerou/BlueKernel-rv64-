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

//! Board description taken from the device tree.
//!
//! On RISC-V the boot protocol hands the DTB address over in `a1`, and the
//! BRS-B recipe allows the device tree (rather than ACPI) to describe the
//! hardware. This module turns that blob into a [`BoardDesc`] so the rest of
//! the kernel never has to repeat a board's addresses by hand.
//!
//! Parsing happens once, during single-threaded boot, while the blob is still
//! intact: the frame allocator knows nothing about the DTB pages, so a later
//! parse could read memory that has already been handed out.

use crate::boards::board_desc::{
    BoardDesc, Bootargs, HartIds, IntcDesc, MemRange, TimerDesc, UartDesc, UartKind,
};
use flat_device_tree::{
    node::FdtNode,
    standard_nodes::{Cpu, MemoryRegion},
    Fdt,
};
use spin::Once;

/// Upper bound on the windows kept from the tree. QEMU `virt` needs one DRAM
/// window and three device windows (CLINT, PLIC, console); embedded boards with
/// fragmented memory stay well inside this.
const MAX_WINDOWS: usize = 8;

/// Offsets of the MTIMER registers inside a CLINT (`riscv,clint0`).
const CLINT_MTIMECMP_OFFSET: usize = 0x4000;
const CLINT_MTIME_OFFSET: usize = 0xbff8;
/// The ACLINT MTIMER puts the same registers at different offsets.
const ACLINT_MTIMECMP_OFFSET: usize = 0x0000;
const ACLINT_MTIME_OFFSET: usize = 0x7ff8;

// Written exactly once by `init` before the scheduler exists, then read-only.
//
// `link_section = ".data"` is load-bearing: boot parses the tree *before*
// `boot::init_runtime` → `init_bss` zeroes `[__bss_start, __bss_end)`, because
// the board's device setup consumes the description. A zero-initialized static
// would land in `.bss` and be wiped right after the parse, leaving `get()`
// returning `None` -- or, worse, a description whose windows were cleared
// underneath it. `boot.rs` pins `INIT_BSS_DONE` and the MMU pins `FRAME_ALLOC`
// to `.data` for exactly this reason.
#[unsafe(link_section = ".data")]
static mut DRAM_WINDOWS: [MemRange; MAX_WINDOWS] = [MemRange::EMPTY; MAX_WINDOWS];
#[unsafe(link_section = ".data")]
static mut MMIO_WINDOWS: [MemRange; MAX_WINDOWS] = [MemRange::EMPTY; MAX_WINDOWS];
#[unsafe(link_section = ".data")]
static BOARD_FROM_DT: Once<BoardDesc> = Once::new();

/// The description parsed at boot, if a device tree was supplied.
pub fn get() -> Option<&'static BoardDesc> {
    BOARD_FROM_DT.get()
}

/// Result of mapping a physical `mhartid` to a logical CPU index using a DTB.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HartLookup {
    /// The hart is enabled in the DTB and maps to this dense CPU index.
    Index(usize),
    /// A usable CPU list was parsed, but this hart is disabled or beyond the
    /// supported hart capacity, so it must park.
    NotEnabled,
    /// No usable DTB/hart table was available; callers fall back to the
    /// compile-time identity mapping.
    NoTree,
}

/// Resolve one hart id directly from the boot DTB, before [`init`] has run.
///
/// `bootstrap` calls this on every hart before any shared state or the cached
/// `BoardDesc` exists. It uses the same enabled-CPU filtering and order as
/// [`desc_from_fdt`], so the logical indexes agree with the cached table.
///
/// # Safety
/// `dtb` must be null or point at a valid flattened device tree readable for
/// the duration of the call.
pub fn hart_lookup_from_dtb(dtb: *const u8, hart_id: usize) -> HartLookup {
    if dtb.is_null() {
        return HartLookup::NoTree;
    }
    // SAFETY: caller passed a bootloader-provided DTB pointer.
    let Ok(fdt) = (unsafe { Fdt::from_ptr(dtb) }) else {
        return HartLookup::NoTree;
    };
    let Some((ids, _)) = collect_harts(&fdt) else {
        return HartLookup::NoTree;
    };
    match ids.index_of(hart_id) {
        Some(index) => HartLookup::Index(index),
        None => HartLookup::NotEnabled,
    }
}

/// Parse `fdt` and remember the result for later consumers.
///
/// Only the first call has an effect; the returned description lives in static
/// storage so it can be handed out as `&'static`.
pub fn init(fdt: &Fdt<'_>) -> Option<&'static BoardDesc> {
    let desc = desc_from_fdt(fdt)?;
    Some(BOARD_FROM_DT.call_once(|| desc))
}

/// Collect the usable DRAM regions described by a raw DTB pointer into `out`.
///
/// This early-boot entry point avoids depending on [`init`] having run: on
/// RISC-V, PMP setup happens in `bootstrap` before `boot::init` parses and
/// caches the board description, and high DRAM windows need PMP coverage from
/// the first instruction of S/U-mode. Returns the number of regions written.
///
/// # Safety
/// `dtb` must be null or point at a valid flattened device tree that remains
/// readable for the duration of the call.
pub fn dram_windows_from_dtb(dtb: *const u8, out: &mut [MemRange]) -> usize {
    if dtb.is_null() {
        return 0;
    }
    // SAFETY: caller passed a valid bootloader-provided DTB pointer.
    let Ok(fdt) = (unsafe { Fdt::from_ptr(dtb) }) else {
        return 0;
    };
    fill_dram_windows(&fdt, out)
}

fn fill_dram_windows(fdt: &Fdt<'_>, out: &mut [MemRange]) -> usize {
    // Walk every root `/memory` node rather than `Fdt::memory()`, which only
    // returns the first node. Firmware may describe non-contiguous RAM as
    // several `/memory@...` nodes (or one node with multiple `reg` entries);
    // PMP coverage and the board description must see all of them.
    let mut len = 0;
    for node in fdt.find_all_nodes("/memory") {
        for region in node.reg() {
            if len == out.len() {
                return len;
            }
            let Some(range) = range_of(region) else {
                continue;
            };
            out[len] = range;
            len += 1;
        }
    }
    len
}

/// Turn a device tree into a [`BoardDesc`].
///
/// Returns `None` when the blob does not describe usable DRAM or a CPU node:
/// a description without those cannot boot anything, and a caller is better
/// off falling back to its compile-time constants.
pub fn desc_from_fdt(fdt: &Fdt<'_>) -> Option<BoardDesc> {
    let mut dram = [MemRange::EMPTY; MAX_WINDOWS];
    let dram_len = fill_dram_windows(fdt, &mut dram);
    if dram_len == 0 {
        return None;
    }

    let mut mmio = [MemRange::EMPTY; MAX_WINDOWS];
    let mut mmio_len = 0;

    let timer = timer_of(fdt, &mut mmio, &mut mmio_len);
    let intc = intc_of(fdt, &mut mmio, &mut mmio_len);
    let uart = uart_of(fdt, &mut mmio, &mut mmio_len);

    let (hart_ids, timebase_hz) = collect_harts(fdt)?;
    let harts = hart_ids.len();
    let bootargs = fdt
        .chosen()
        .ok()
        .and_then(|chosen| chosen.bootargs())
        .map_or(Bootargs::EMPTY, Bootargs::new);

    // SAFETY: `init` runs once, single-threaded, before any thread exists; the
    // slices below are only ever read afterwards.
    unsafe {
        DRAM_WINDOWS = dram;
        MMIO_WINDOWS = mmio;
    }
    // SAFETY: as above -- these are our own statics, fully written and never
    // mutated after `init` returns.
    let dram_windows: &'static [MemRange; MAX_WINDOWS] =
        unsafe { &*core::ptr::addr_of!(DRAM_WINDOWS) };
    let mmio_windows: &'static [MemRange; MAX_WINDOWS] =
        unsafe { &*core::ptr::addr_of!(MMIO_WINDOWS) };

    Some(BoardDesc {
        dram: &dram_windows[..dram_len],
        mmio: &mmio_windows[..mmio_len],
        uart,
        intc,
        timer,
        harts,
        hart_ids,
        timebase_hz,
        bootargs,
    })
}

/// Collect enabled harts in device-tree order.
///
/// Returns `None` when the tree has no CPU node or no enabled hart, so callers
/// treat it the same as a DTB without a usable CPU description and fall back to
/// the compile-time board description.
fn collect_harts(fdt: &Fdt<'_>) -> Option<(HartIds, u64)> {
    let mut cpus = fdt.cpus();
    let first = cpus.next()?;
    let timebase_hz = first.timebase_frequency().ok()? as u64;
    let mut ids = HartIds::EMPTY;
    push_enabled_hart(&mut ids, first);
    for cpu in cpus {
        push_enabled_hart(&mut ids, cpu);
    }
    if ids.is_empty() {
        return None;
    }
    Some((ids, timebase_hz))
}

fn push_enabled_hart(ids: &mut HartIds, cpu: Cpu<'_, '_>) {
    if !cpu_enabled(cpu) {
        return;
    }
    let Ok(cpu_ids) = cpu.ids() else {
        return;
    };
    let Ok(hart_id) = cpu_ids.first() else {
        return;
    };
    let _ = ids.push(hart_id);
}

/// A CPU node is schedulable unless firmware marks it disabled or failed.
fn cpu_enabled(cpu: Cpu<'_, '_>) -> bool {
    let Some(status) = cpu.property("status").and_then(|prop| prop.as_str()) else {
        return true;
    };
    status != "disabled" && !status.starts_with("fail")
}

fn range_of(region: MemoryRegion) -> Option<MemRange> {
    let size = region.size?;
    if size == 0 {
        return None;
    }
    let start = region.starting_address as usize;
    let end = start.checked_add(size)?;
    Some(MemRange::new(start, end))
}

fn push(mmio: &mut [MemRange; MAX_WINDOWS], len: &mut usize, range: MemRange) {
    if *len < MAX_WINDOWS {
        mmio[*len] = range;
        *len += 1;
    }
}

/// CLINT or ACLINT MTIMER, whichever the tree describes.
fn timer_of(fdt: &Fdt<'_>, mmio: &mut [MemRange; MAX_WINDOWS], len: &mut usize) -> TimerDesc {
    if let Some(node) = fdt.find_compatible(&["riscv,clint0", "sifive,clint0"]) {
        let window = node.reg().next().and_then(range_of);
        // A CLINT carries the MSIP registers at its own base.
        let msip = window.map(|w| w.start);
        return timer_from(
            node,
            mmio,
            len,
            CLINT_MTIME_OFFSET,
            CLINT_MTIMECMP_OFFSET,
            msip,
        );
    }
    if let Some(node) = fdt.find_compatible(&["riscv,aclint-mtimer", "sifive,aclint-mtimer"]) {
        return timer_from(
            node,
            mmio,
            len,
            ACLINT_MTIME_OFFSET,
            ACLINT_MTIMECMP_OFFSET,
            aclint_msip(fdt),
        );
    }
    TimerDesc::None
}

/// The ACLINT software-interrupt block, which the spec makes a device of its
/// own. Both spellings appear in the wild; `sswi` is the supervisor-level one.
///
/// The window is not added to `mmio`: every layout we parse keeps it inside the
/// CLINT/MTIMER window that is already recorded.
fn aclint_msip(fdt: &Fdt<'_>) -> Option<usize> {
    let node = fdt.find_compatible(&[
        "riscv,aclint-msip",
        "riscv,aclint-sswi",
        "sifive,aclint-msip",
        "sifive,aclint-sswi",
    ])?;
    let window = node.reg().next().and_then(range_of)?;
    Some(window.start)
}

fn timer_from(
    node: FdtNode<'_, '_>,
    mmio: &mut [MemRange; MAX_WINDOWS],
    len: &mut usize,
    mtime_offset: usize,
    mtimecmp_offset: usize,
    msip: Option<usize>,
) -> TimerDesc {
    let Some(window) = node.reg().next().and_then(range_of) else {
        return TimerDesc::None;
    };
    push(mmio, len, window);
    TimerDesc::Clint {
        mtime: window.start + mtime_offset,
        mtimecmp: window.start + mtimecmp_offset,
        msip,
    }
}

fn intc_of(fdt: &Fdt<'_>, mmio: &mut [MemRange; MAX_WINDOWS], len: &mut usize) -> IntcDesc {
    let Some(node) = fdt.find_compatible(&["riscv,plic0", "sifive,plic-1.0.0"]) else {
        return IntcDesc::None;
    };
    let Some(window) = node.reg().next().and_then(range_of) else {
        return IntcDesc::None;
    };
    push(mmio, len, window);
    IntcDesc::Plic { base: window.start }
}

/// The console, located through `/chosen/stdout-path`.
///
/// A window whose driver family is not known here is still recorded in `mmio`
/// but reported as no console: the address is useful, the driver is not.
fn uart_of(fdt: &Fdt<'_>, mmio: &mut [MemRange; MAX_WINDOWS], len: &mut usize) -> Option<UartDesc> {
    let chosen = fdt.chosen().ok()?;
    let stdout = chosen.stdout()?;
    let node = stdout.node();
    let window = node.reg().next().and_then(range_of)?;
    push(mmio, len, window);
    let kind = uart_kind(node)?;
    let irq = node.interrupts().next().unwrap_or(0) as u32;
    Some(UartDesc {
        base: window.start,
        irq,
        kind,
    })
}

fn uart_kind(node: FdtNode<'_, '_>) -> Option<UartKind> {
    let compatible = node.compatible()?;
    for name in compatible.all() {
        if name.starts_with("ns16550") {
            return Some(UartKind::Ns16550);
        }
        if name == "snps,dw-apb-uart" {
            return Some(UartKind::DwApb);
        }
    }
    None
}
