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

// Snapshot code predates edition 2024; keep the CSR-writing body unchanged.
// The only unsafety is the per-hart PMP CSR write documented below.
#![allow(unsafe_op_in_unsafe_fn)]

//! Physical memory protection, sized for the one thing the kernel needs today:
//! letting S/U-mode touch memory at all.
//!
//! # Why this is not optional
//!
//! RISC-V checks PMP **before** translation, and the spec is blunt about the
//! no-match case: an S-mode or U-mode access that matches no PMP entry **fails**,
//! while an M-mode access that matches no entry succeeds. A kernel that never
//! programs PMP therefore behaves exactly like a machine where U-mode has no
//! memory at all: the first instruction fetch of the first user image raises
//! `mcause = 1` (instruction access fault) with `mepc`/`mtval` at the image's
//! entry point — the symptom that took a debug session to trace back here,
//! because everything else (satp mode, PTE flags, translation walk) was already
//! correct.
//!
//! # What the current policy is
//!
//! Entry 0 is one NAPOT window covering the low 4 GiB; memory above 4 GiB is
//! discovered from the boot DTB and covered by entries 1..7, all `R | W | X`,
//! `L = 0`:
//!
//! - `L = 0` keeps M-mode unrestricted. Per the spec, an M-mode access is only
//!   permission-checked against an entry when that entry is locked, so the
//!   kernel keeps its full run of the machine.
//! - The 4 GiB hole covers QEMU `virt` RAM (0x8000_0000) and the image base
//!   (0x0001_0000), so small machines work without teaching early boot the
//!   memory map; high windows come from the device tree's `/memory` nodes.
//!
//! This is deliberately coarse. U-mode's *virtual* reach is already fenced in
//! by the per-process page table, which maps only the image's own segments;
//! PMP is the physical backstop that makes the access legal in the first place.
//!
//! PMP applies to S-mode just as it does to U-mode, so this same low-4 GiB
//! window is also the access grant an eventual S-mode kernel/payload needs.
//! The helper keeps its historical `open_user_window` name for the existing
//! M-mode boot path; S-mode bring-up reuses it rather than installing a
//! second, overlapping entry.
//!
//! **Not an isolation boundary yet.** The user stack and kernel allocations
//! come from the same buddy/slab pools, so a single NAPOT window cannot restrict
//! U-mode to process-owned physical pages. The current policy proves that user
//! execution works; it does not protect kernel memory from a malicious user
//! program. Tightening it to the actual RAM window (and eventually to per-process
//! pages or an IOMMU) belongs to the board/mm layer, which knows the memory map.

/// Byte 0 of `pmpcfg0`: entry 0's flags, `R | W | X | A = NAPOT (3)`, `L = 0`.
///
/// `L` must stay clear: a locked entry would also gate M-mode against these
/// permissions, and a locked entry can never be unlocked again before reset.
const CFG_RWX_NAPOT: usize = 0b0001_1111;

/// Base NAPOT entry 0 covers: the low 4 GiB.
#[cfg(target_pointer_width = "64")]
const LOW_WINDOW_END: usize = 1 << 32;

/// Extra PMP entries available after entry 0. On RV64 `pmpcfg0` packs
/// entries 0..7, so seven high-memory windows fit alongside the low-4-GiB
/// entry; this covers up to 4 GiB + (4+8+...+256) GiB = 512 GiB of RAM.
#[cfg(target_pointer_width = "64")]
const EXTRA_PMP_ENTRIES: usize = 7;

/// `pmpaddr0` for a NAPOT region of `2^32` bytes starting at 0.
///
/// NAPOT encodes base and size in one register: the number of trailing ones
/// `k` in `pmpaddr` gives a size of `2^(k + 3)`, and the address is everything
/// above those ones, shifted left by 2. `size = 2^32` needs `k = 29` trailing
/// ones, i.e. `2^29 - 1` with zero high bits — base 0, size 4 GiB.
const PMPADDR0_NAPOT_4GIB: usize = (1 << 29) - 1;

const _: () = assert!(PMPADDR0_NAPOT_4GIB == 0x1fff_ffff);

/// Encode a NAPOT PMP address register for `[base, base + size)`.
///
/// NAPOT requires a power-of-two size and a base aligned to that size. The
/// encoding leaves `k` trailing ones in `pmpaddr`, where `size = 2^(k+3)`.
#[cfg(target_pointer_width = "64")]
fn napot_address(base: usize, size: usize) -> Option<usize> {
    if size < 8 || !size.is_power_of_two() || base & (size - 1) != 0 {
        return None;
    }
    let trailing_ones = (size >> 3) - 1;
    Some((base >> 2) | trailing_ones)
}

/// Split the part of `[start, end)` above the low 4 GiB into the largest
/// aligned power-of-two chunks that fit in `out`. Returns the number of chunks.
///
/// DRAM windows in device trees are normally power-of-two aligned, so one or
/// two entries cover them; the split loop also handles a window that straddles
/// the 4 GiB boundary or has a non-power-of-two size.
#[cfg(target_pointer_width = "64")]
fn split_high_dram(start: usize, end: usize, out: &mut [(usize, usize)]) -> usize {
    let mut cur = start.max(LOW_WINDOW_END);
    let mut count = 0;
    while cur < end && count < out.len() {
        let remaining = end - cur;
        let align_size = cur & cur.wrapping_neg();
        // Largest power of two not exceeding `remaining`.
        let fit_size = 1usize << (usize::BITS - 1 - remaining.leading_zeros());
        let size = align_size.min(fit_size);
        if size < 8 {
            break;
        }
        out[count] = (cur, size);
        count += 1;
        cur = match cur.checked_add(size) {
            Some(next) => next,
            None => break,
        };
    }
    count
}

/// Write `pmpaddrN` for one of the extra NAPOT entries.
#[cfg(target_pointer_width = "64")]
unsafe fn write_extra_pmpaddr(index: usize, addr: usize) {
    match index {
        1 => unsafe {
            core::arch::asm!("csrw pmpaddr1, {addr}", addr = in(reg) addr, options(nostack))
        },
        2 => unsafe {
            core::arch::asm!("csrw pmpaddr2, {addr}", addr = in(reg) addr, options(nostack))
        },
        3 => unsafe {
            core::arch::asm!("csrw pmpaddr3, {addr}", addr = in(reg) addr, options(nostack))
        },
        4 => unsafe {
            core::arch::asm!("csrw pmpaddr4, {addr}", addr = in(reg) addr, options(nostack))
        },
        5 => unsafe {
            core::arch::asm!("csrw pmpaddr5, {addr}", addr = in(reg) addr, options(nostack))
        },
        6 => unsafe {
            core::arch::asm!("csrw pmpaddr6, {addr}", addr = in(reg) addr, options(nostack))
        },
        7 => unsafe {
            core::arch::asm!("csrw pmpaddr7, {addr}", addr = in(reg) addr, options(nostack))
        },
        _ => {}
    }
}

/// Program an extra RWX NAPOT entry inside `pmpcfg0`, preserving unrelated
/// entries. Entry is disabled before its address changes, as in entry 0.
#[cfg(target_pointer_width = "64")]
unsafe fn enable_extra_entry(index: usize, addr: usize) {
    let shift = index * 8;
    let clear = !(0xffusize << shift);
    let cfg: usize;
    unsafe {
        core::arch::asm!("csrr {cfg}, pmpcfg0", cfg = out(reg) cfg, options(nostack));
        let disabled = cfg & clear;
        core::arch::asm!(
            "csrw pmpcfg0, {cfg}",
            cfg = in(reg) disabled,
            options(nostack)
        );
        write_extra_pmpaddr(index, addr);
        let enabled = disabled | (CFG_RWX_NAPOT << shift);
        core::arch::asm!(
            "csrw pmpcfg0, {cfg}",
            "fence",
            cfg = in(reg) enabled,
            options(nostack)
        );
    }
}

/// Open the low 4 GiB and any DRAM windows above it to S-mode and U-mode.
///
/// Must run on **every** hart.
///
/// `pmpcfg0`/`pmpaddr0` are per-hart CSRs with no inheritance: a hart that skips
/// this call faults on the first user access it ever makes, which on an SMP
/// machine surfaces as a crash that depends on which hart the scheduler
/// happened to run the thread on.
///
/// The low-4-GiB entry covers QEMU `virt` and small boards; memory above 4 GiB
/// is discovered from the DTB passed in `a1` and covered with entries 1..7,
/// also NAPOT. The address is written before the config byte so the hart never
/// sees a configured entry whose address is still whatever reset left there.
///
/// # Safety
///
/// Writes machine CSRs; call once per hart during early boot, before any thread
/// can enter U-mode or S-mode. `dtb` must be null or point at a valid flattened
/// device tree.
#[cfg(target_pointer_width = "64")]
pub(crate) unsafe fn open_user_window(dtb: *const u8) {
    // Read-modify-write the low byte: `pmpcfg0` packs four (rv32) or eight
    // (rv64) entries, and a plain `csrw` would clear whatever a bootloader or
    // firmware left in entries 1..N. The `fence` orders the CSR writes before
    // any later access that PMP will check.
    let cfg: usize;
    unsafe {
        core::arch::asm!(
            "csrr {cfg}, pmpcfg0",
            // Disable entry 0 *before* the address changes: with a bootloader that
            // already left it enabled, writing `pmpaddr0` first would expose one
            // instruction's worth of "new address, still enabled" to the hart.
            "andi {cfg}, {cfg}, -256",
            "csrw pmpcfg0, {cfg}",
            "csrw pmpaddr0, {addr}",
            "or {cfg}, {cfg}, {entry}",
            "csrw pmpcfg0, {cfg}",
            "fence",
            cfg = out(reg) cfg,
            addr = in(reg) PMPADDR0_NAPOT_4GIB,
            entry = in(reg) CFG_RWX_NAPOT,
            options(nostack),
        );
    }

    let mut dram = [crate::boards::board_desc::MemRange::EMPTY; 8];
    let dram_len = crate::boards::fdt_source::dram_windows_from_dtb(dtb, &mut dram);
    let mut chunks = [(0usize, 0usize); EXTRA_PMP_ENTRIES];
    let mut chunk_count = 0;
    for range in &dram[..dram_len] {
        if chunk_count == EXTRA_PMP_ENTRIES {
            break;
        }
        chunk_count += split_high_dram(
            range.start,
            range.end,
            &mut chunks[chunk_count..EXTRA_PMP_ENTRIES],
        );
    }
    for (i, &(base, size)) in chunks[..chunk_count].iter().enumerate() {
        if let Some(addr) = napot_address(base, size) {
            let index = i + 1;
            if index <= EXTRA_PMP_ENTRIES {
                unsafe { enable_extra_entry(index, addr) };
            }
        }
    }
}

/// 32-bit boards have no MMU and no user processes (`mmu` is compiled out), so
/// there is nothing to protect and nothing that would observe the entry.
#[cfg(not(target_pointer_width = "64"))]
pub(crate) unsafe fn open_user_window(_dtb: *const u8) {}

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    #[test]
    fn napot_encoding_matches_the_specification() {
        assert_eq!(napot_address(0, 1 << 32), Some(PMPADDR0_NAPOT_4GIB));
        assert_eq!(
            napot_address(0x1_0000_0000, 1 << 31),
            Some(0x4000_0000 | 0x0fff_ffff)
        );
        assert_eq!(
            napot_address(0x8000_0000, 0x10000),
            Some(0x2000_0000 | 0x1fff)
        );
        assert_eq!(napot_address(0x1000, 0x1000), Some(0x400 | 0x1ff));
        assert_eq!(napot_address(0x1001, 0x1000), None);
        assert_eq!(napot_address(0, 0x1000), Some(0x1ff));
        assert_eq!(napot_address(0, 4), None);
    }

    #[test]
    fn high_dram_windows_are_split_into_aligned_napot_chunks() {
        let mut chunks = [(0usize, 0usize); 4];
        assert_eq!(split_high_dram(0x8000_0000, 0x1_8000_0000, &mut chunks), 1);
        assert_eq!(chunks[0], (0x1_0000_0000, 0x8000_0000));

        let mut chunks = [(0usize, 0usize); 4];
        assert_eq!(split_high_dram(0x8000_0000, 0x2_0000_0000, &mut chunks), 1);
        assert_eq!(chunks[0], (0x1_0000_0000, 0x1_0000_0000));

        let mut chunks = [(0usize, 0usize); 4];
        assert_eq!(
            split_high_dram(0x1_0000_0000, 0x1_6000_0000, &mut chunks),
            2
        );
        assert_eq!(chunks[0], (0x1_0000_0000, 0x4000_0000));
        assert_eq!(chunks[1], (0x1_4000_0000, 0x2000_0000));

        let mut chunks = [(0usize, 0usize); 4];
        assert_eq!(split_high_dram(0, 0x8000_0000, &mut chunks), 0);

        // 512 GiB guest: 4 GiB..512 GiB splits into seven aligned chunks
        // (4+8+16+32+64+128+256 GiB), exactly the new PMP high-window count.
        let mut chunks = [(0usize, 0usize); EXTRA_PMP_ENTRIES];
        assert_eq!(
            split_high_dram(0x8000_0000, 0x80_0000_0000, &mut chunks),
            EXTRA_PMP_ENTRIES
        );
        assert_eq!(chunks[0], (0x1_0000_0000, 0x1_0000_0000));
        assert_eq!(chunks[6], (0x40_0000_0000, 0x40_0000_0000));
    }
}
