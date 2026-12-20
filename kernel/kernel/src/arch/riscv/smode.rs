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

//! Supervisor-mode (S-mode) bring-up primitives for RV64.
//!
//! Today BlueOS boots the kernel in M-mode and runs user programs in U-mode.
//! This module is the *peripheral preparation* for a future S-mode kernel or
//! payload: delegation masks, Supervisor CSR accessors, trap-vector setup and
//! a controlled `mret` into S-mode. Nothing here is called by the existing
//! `user::bootstrap` path, so the M-mode kernel behavior stays unchanged until
//! the switch is deliberate.
//!
//! The delegation mask deliberately keeps `ecall from S-mode` (cause 9) out of
//! S-mode: that trap is the SBI call path back to M-mode firmware. Delegating
//! it would turn every console/timer/IPI call into an infinite loop inside the
//! supervisor payload.

#![allow(dead_code)]

use super::{
    MIE_SEIE, MIE_SSIE, MIE_STIE, MSTATUS_FS_INITIAL, MSTATUS_MIE, MSTATUS_MPIE, MSTATUS_MPP_MASK,
    MSTATUS_MPP_S,
};

// Common exception causes (RISC-V Privileged spec, section 3.1.15).
pub const CAUSE_INSTRUCTION_MISALIGNED: usize = 0;
pub const CAUSE_INSTRUCTION_ACCESS_FAULT: usize = 1;
pub const CAUSE_ILLEGAL_INSTRUCTION: usize = 2;
pub const CAUSE_BREAKPOINT: usize = 3;
pub const CAUSE_LOAD_MISALIGNED: usize = 4;
pub const CAUSE_LOAD_ACCESS_FAULT: usize = 5;
pub const CAUSE_STORE_MISALIGNED: usize = 6;
pub const CAUSE_STORE_ACCESS_FAULT: usize = 7;
pub const CAUSE_ECALL_FROM_U: usize = 8;
pub const CAUSE_ECALL_FROM_S: usize = 9;
pub const CAUSE_ECALL_FROM_M: usize = 11;
pub const CAUSE_INSTRUCTION_PAGE_FAULT: usize = 12;
pub const CAUSE_LOAD_PAGE_FAULT: usize = 13;
pub const CAUSE_STORE_PAGE_FAULT: usize = 15;

/// Exceptions a supervisor kernel expects to handle itself.
///
/// Includes U-mode ecall (syscalls) and page faults, excludes S-mode ecall
/// (the SBI call path) and every M-mode cause.
pub const MEDELEG_SMODE_MASK: usize = (1 << CAUSE_INSTRUCTION_MISALIGNED)
    | (1 << CAUSE_INSTRUCTION_ACCESS_FAULT)
    | (1 << CAUSE_ILLEGAL_INSTRUCTION)
    | (1 << CAUSE_BREAKPOINT)
    | (1 << CAUSE_LOAD_MISALIGNED)
    | (1 << CAUSE_LOAD_ACCESS_FAULT)
    | (1 << CAUSE_STORE_MISALIGNED)
    | (1 << CAUSE_STORE_ACCESS_FAULT)
    | (1 << CAUSE_ECALL_FROM_U)
    | (1 << CAUSE_INSTRUCTION_PAGE_FAULT)
    | (1 << CAUSE_LOAD_PAGE_FAULT)
    | (1 << CAUSE_STORE_PAGE_FAULT);

const _: () = assert!(MEDELEG_SMODE_MASK & (1 << CAUSE_ECALL_FROM_S) == 0);
const _: () = assert!(MEDELEG_SMODE_MASK & (1 << CAUSE_ECALL_FROM_M) == 0);

/// Supervisor-level interrupts: software, timer and external.
pub const MIDELEG_SMODE_MASK: usize = MIE_SSIE | MIE_STIE | MIE_SEIE;

/// `sstatus` bits are a restricted view of `mstatus`; these are the ones the
/// S-mode bring-up code needs. The numerical values match the M-mode CSR.
pub const SSTATUS_SIE: usize = 1 << 1;
pub const SSTATUS_SPIE: usize = 1 << 5;
pub const SSTATUS_SPP: usize = 1 << 8;
pub const SSTATUS_SUM: usize = 1 << 18;
pub const SSTATUS_MXR: usize = 1 << 19;

/// `stvec` mode field (`MODE[1:0]`).
pub const STVEC_MODE_MASK: usize = 0b11;
pub const STVEC_MODE_DIRECT: usize = 0;
pub const STVEC_MODE_VECTORED: usize = 1;

/// Encode a trap-vector base with its mode bits.
///
/// The base must be 4-byte aligned; low bits are reserved for the mode.
pub const fn trap_vector(base: usize, mode: usize) -> usize {
    (base & !STVEC_MODE_MASK) | (mode & STVEC_MODE_MASK)
}

macro_rules! csr_read {
    ($name:ident, $csr:literal) => {
        /// Read a per-hart CSR.
        ///
        /// # Safety
        /// The hart must implement the CSR (including the relevant privilege
        /// extension) and the caller must be in a mode allowed to read it.
        #[inline]
        pub unsafe fn $name() -> usize {
            let value: usize;
            unsafe {
                core::arch::asm!(
                    concat!("csrr {value}, ", $csr),
                    value = out(reg) value,
                    options(nostack, nomem),
                );
            }
            value
        }
    };
}

macro_rules! csr_write {
    ($name:ident, $csr:literal) => {
        /// Write a per-hart CSR.
        ///
        /// # Safety
        /// The hart must implement the CSR and the caller must be in M-mode
        /// (or otherwise allowed to write it) with the target state serialized.
        #[inline]
        pub unsafe fn $name(value: usize) {
            unsafe {
                core::arch::asm!(
                    concat!("csrw ", $csr, ", {value}"),
                    value = in(reg) value,
                    options(nostack, nomem),
                );
            }
        }
    };
}

macro_rules! csr_set {
    ($name:ident, $csr:literal) => {
        /// Set bits in a per-hart CSR.
        ///
        /// # Safety
        /// The hart must implement the CSR and the caller must be allowed to
        /// modify it.
        #[inline]
        pub unsafe fn $name(bits: usize) {
            unsafe {
                core::arch::asm!(
                    concat!("csrs ", $csr, ", {bits}"),
                    bits = in(reg) bits,
                    options(nostack, nomem),
                );
            }
        }
    };
}

csr_read!(read_medeleg, "medeleg");
csr_write!(write_medeleg, "medeleg");
csr_read!(read_mideleg, "mideleg");
csr_write!(write_mideleg, "mideleg");
csr_read!(read_mcounteren, "mcounteren");
csr_write!(write_mcounteren, "mcounteren");
csr_set!(set_mcounteren, "mcounteren");
csr_read!(read_mstatus, "mstatus");
csr_write!(write_mstatus, "mstatus");
csr_read!(read_mepc, "mepc");
csr_write!(write_mepc, "mepc");

csr_read!(read_sstatus, "sstatus");
csr_write!(write_sstatus, "sstatus");
csr_read!(read_sie, "sie");
csr_write!(write_sie, "sie");
csr_set!(set_sie, "sie");
csr_read!(read_sip, "sip");
csr_read!(read_stvec, "stvec");
csr_write!(write_stvec, "stvec");
csr_read!(read_scounteren, "scounteren");
csr_write!(write_scounteren, "scounteren");
csr_set!(set_scounteren, "scounteren");
csr_read!(read_sscratch, "sscratch");
csr_write!(write_sscratch, "sscratch");
csr_read!(read_sepc, "sepc");
csr_write!(write_sepc, "sepc");
csr_read!(read_scause, "scause");
csr_read!(read_stval, "stval");
csr_read!(read_satp, "satp");
csr_write!(write_satp, "satp");

const COUNTEREN_CY_TM_IR: usize = (1 << 0) | (1 << 1) | (1 << 2);

/// Program `medeleg`/`mideleg` for an S-mode payload on this hart.
///
/// Preserves unrelated delegation bits already set by firmware, while always
/// clearing S-mode ecall (SBI) from `medeleg`.
///
/// # Safety
/// Per-hart M-mode CSR write. Call once on every hart that has the S
/// extension, before entering S-mode; no S/U thread may be running on this
/// hart yet.
pub unsafe fn delegate_to_supervisor() {
    unsafe {
        let medeleg = read_medeleg();
        write_medeleg((medeleg | MEDELEG_SMODE_MASK) & !(1 << CAUSE_ECALL_FROM_S));
        let mideleg = read_mideleg();
        write_mideleg(mideleg | MIDELEG_SMODE_MASK);
    }
}

/// Let S-mode read `time`/`cycle`/`instret` and let S-mode pass those reads
/// through to U-mode via `scounteren`.
///
/// `mcounteren` is the M-mode gate; with S-mode implemented, `scounteren` is
/// the second gate that U-mode reads additionally require. Call this in
/// M-mode before dropping to S-mode.
///
/// # Safety
/// Requires the S extension (so `scounteren` exists); per-hart M-mode CSR
/// writes, before any S/U thread runs on this hart.
pub unsafe fn open_counters_to_supervisor() {
    unsafe {
        set_mcounteren(COUNTEREN_CY_TM_IR);
        set_scounteren(COUNTEREN_CY_TM_IR);
    }
}

/// Install the direct S-mode trap vector.
///
/// # Safety
/// `vector` must point at a valid S-mode trap entry aligned to 4 bytes; the
/// caller must have set up the S-mode stack/scratch conventions that the
/// entry expects.
pub unsafe fn install_trap_vector(vector: usize) {
    unsafe { write_stvec(trap_vector(vector, STVEC_MODE_DIRECT)) };
}

/// Switch `satp` from M-mode before entering S-mode and invalidate stale
/// translations on this hart.
///
/// # Safety
/// The root table encoded in `satp` must be live and mapped through the
/// direct map as long as S-mode uses it.
pub unsafe fn switch_supervisor_satp(satp: usize) {
    unsafe {
        write_satp(satp);
        core::arch::asm!("sfence.vma zero, zero", options(nostack));
    }
}

/// Enter S-mode at `entry` with `a0`/`a1` as the first two arguments.
///
/// Sets `mepc`, `mstatus.MPP = S`, `MPIE = 1` and the initial `FS` state. S-mode
/// interrupts start masked (`sstatus.SIE = 0`); the payload enables them after
/// installing `stvec`. `satp` is left untouched so the caller can choose bare
/// or Sv39 entry explicitly (see [`switch_supervisor_satp`]).
///
/// # Safety
/// The hart must implement S-mode, the payload at `entry` must be mapped for
/// S-mode fetch under the current PMP/satp policy, and all M-mode trap state
/// must already be programmed. Does not return.
#[inline(never)]
pub unsafe fn enter_supervisor(entry: usize, a0: usize, a1: usize) -> ! {
    unsafe {
        let mut status = read_mstatus();
        status &= !(MSTATUS_MIE | MSTATUS_MPP_MASK | SSTATUS_SIE);
        status |= MSTATUS_MPP_S | MSTATUS_MPIE | MSTATUS_FS_INITIAL;
        write_mstatus(status);
        write_mepc(entry);
        write_sscratch(0);
        // Fixed-register inputs make the compiler put the arguments in a0/a1
        // before `mret`; a pair of `mv`s with generic registers could alias
        // and overwrite one argument with the other.
        core::arch::asm!(
            "mret",
            in("a0") a0,
            in("a1") a1,
            options(noreturn, nostack),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    #[test]
    fn delegation_never_hands_sbi_calls_to_smode() {
        // Keep the mask opaque to the optimizer so these remain runtime test
        // assertions rather than `clippy::assertions_on_constants` hits.
        let mask = core::hint::black_box(MEDELEG_SMODE_MASK);
        assert!(mask & (1 << core::hint::black_box(CAUSE_ECALL_FROM_U)) != 0);
        assert!(mask & (1 << core::hint::black_box(CAUSE_ECALL_FROM_S)) == 0);
        assert!(mask & (1 << core::hint::black_box(CAUSE_ECALL_FROM_M)) == 0);
        assert!(mask & (1 << core::hint::black_box(CAUSE_LOAD_PAGE_FAULT)) != 0);
        assert!(mask & (1 << core::hint::black_box(CAUSE_STORE_PAGE_FAULT)) != 0);
    }

    #[test]
    fn interrupt_delegation_is_only_the_supervisor_set() {
        let mask = core::hint::black_box(MIDELEG_SMODE_MASK);
        assert_eq!(mask, core::hint::black_box(MIE_SSIE | MIE_STIE | MIE_SEIE));
        assert_eq!(mask & (1 << 7), 0); // MTI stays in M-mode
        assert_eq!(mask & (1 << 3), 0); // MSI stays in M-mode
        assert_eq!(mask & (1 << 11), 0); // MEI stays in M-mode
    }

    #[test]
    fn trap_vector_keeps_mode_bits_and_aligns_base() {
        assert_eq!(trap_vector(0x8000_0003, STVEC_MODE_DIRECT), 0x8000_0000);
        assert_eq!(trap_vector(0x8000_0000, STVEC_MODE_VECTORED), 0x8000_0001);
        assert_eq!(trap_vector(0x8000_0002, STVEC_MODE_DIRECT), 0x8000_0000);
    }

    #[test]
    fn supervisor_sstatus_bits_match_mstatus_layout() {
        assert_eq!(SSTATUS_SIE, 1 << 1);
        assert_eq!(SSTATUS_SPIE, 1 << 5);
        assert_eq!(SSTATUS_SPP, 1 << 8);
        assert_eq!(SSTATUS_SUM, 1 << 18);
        assert_eq!(SSTATUS_MXR, 1 << 19);
    }
}
