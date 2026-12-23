// Copyright (c) 2025 vivo Mobile Communication Co., Ltd.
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

pub(crate) mod irq;
// What the hart implements, read from `misa`. Compiles on RV32 too: `misa`
// exists there and the width prefix follows the hart, not the target.
pub(crate) mod isa;
// Sv39 page tables need 64-bit registers. The 32-bit RISC-V boards compile
// this module too, so the paging half is gated on the target architecture
// rather than a Kconfig option. `mmu.rs` itself depends only on `core` and is
// therefore also includable in host unit tests.
#[cfg(target_arch = "riscv64")]
pub(crate) mod mmu;
// Sv39 descriptor encoding for the generic `PageMapper`. Only RV64 has a usable
// MMU and only when the shared paging layer is compiled in, so both gates are
// required; RV32 keeps its existing module set byte-for-byte.
#[cfg(all(paging, target_arch = "riscv64"))]
pub(crate) mod page;
// PMP opens the low 4 GiB to S/U-mode. The function body is itself gated on
// target_pointer_width = 64, so this declaration is safe on every board.
mod pmp;
// S-mode bring-up and SBI client scaffolding for RV64. These modules are kept
// out of the M-mode boot path until the S-mode kernel switch is deliberate.
#[cfg(target_arch = "riscv64")]
pub(crate) mod sbi;
// The UEFI side of the boot contract: memory-map handoff published in
// `/chosen`. Pure enough to unit-test on the host, which is the whole point --
// the firmware half (PE/COFF entry, ExitBootServices) is a build concern.
#[cfg(target_arch = "riscv64")]
pub(crate) mod smode;
mod trap;
// Cross-hart TLB invalidation. RV64-only: the 32-bit boards it shares a
// directory with have no MMU to invalidate.
#[cfg(target_arch = "riscv64")]
pub(crate) mod tlb;
#[cfg(target_arch = "riscv64")]
pub(crate) mod uefi;
// RV64-only user/kernel boundary (privilege, satp switching, U-mode boot
// entry, per-hart syscall frame). Re-exported flat so every existing caller
// keeps its path: `arch::switch_user_address_space`, `arch::riscv::bootstrap`,
// `boot_dtb_addr`, `Context::init_user`, ... all resolve through here.
#[cfg(target_arch = "riscv64")]
mod user;
#[cfg(target_arch = "riscv64")]
pub use user::*;

use crate::{
    boards, irq as sysirq, mm::PhysicalAddress, scheduler, scheduler::ContextSwitchHookHolder,
    support::DisableInterruptGuard,
};
use core::{
    cell::Cell,
    intrinsics::unlikely,
    mem::offset_of,
    sync::atomic::{compiler_fence, AtomicUsize, Ordering},
};
pub use trap::*;

pub(crate) const NR_SWITCH: usize = !0;

/// Storage capacity for per-CPU tables, not the number of configured CPUs.
///
/// RV64 derives the active hart count and physical-to-logical map from the
/// boot DTB at runtime. The capacity matches the 32 boot-stack slots in the
/// RV64 linker script (512 KiB / 16 KiB per hart). RV32 has no DTB boot
/// protocol, so its compile-time core count remains the capacity.
pub(crate) const MAX_CORES: usize = if cfg!(target_arch = "riscv64") {
    crate::boards::board_desc::MAX_HARTS
} else {
    blueos_kconfig::CONFIG_NUM_CORES as usize
};

const INITIAL_CPU_COUNT: usize = {
    let configured = blueos_kconfig::CONFIG_NUM_CORES as usize;
    if configured > MAX_CORES {
        MAX_CORES
    } else {
        configured
    }
};

// `.data` on RV64: `parse_boot_dtb` records the DTB hart count before
// `init_bss` clears `.bss`. Keeping the initializer non-zero also preserves the
// compile-time fallback when no DTB is supplied.
#[unsafe(link_section = ".data")]
static CPU_COUNT: AtomicUsize = AtomicUsize::new(INITIAL_CPU_COUNT);

const UNMAPPED_CPU: usize = usize::MAX;
// Both directions of the hart-id map are populated by `bootstrap` before any
// shared kernel state is touched, so they live in `.data` for the same reason
// as `CPU_COUNT` above.
#[unsafe(link_section = ".data")]
static HART_TO_CPU: [AtomicUsize; MAX_CORES] =
    [const { AtomicUsize::new(UNMAPPED_CPU) }; MAX_CORES];
#[unsafe(link_section = ".data")]
static CPU_TO_HART: [AtomicUsize; MAX_CORES] =
    [const { AtomicUsize::new(UNMAPPED_CPU) }; MAX_CORES];

/// Number of CPUs that have a usable logical slot on this boot.
pub(crate) fn cpu_count() -> usize {
    #[cfg(target_arch = "riscv64")]
    {
        CPU_COUNT.load(Ordering::Acquire).min(MAX_CORES)
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        INITIAL_CPU_COUNT
    }
}

/// Publish the active CPU count discovered from the DTB (RV64) or leave the
/// compile-time fallback untouched on architectures with static CPU topology.
pub(crate) fn set_cpu_count(count: usize) {
    #[cfg(target_arch = "riscv64")]
    CPU_COUNT.store(count.min(MAX_CORES), Ordering::Release);
    #[cfg(not(target_arch = "riscv64"))]
    let _ = count;
}

/// Whether a hart has run `bootstrap` and therefore has a designated hart id.
///
/// Anything that addresses another hart by hardware — an IPI, a timer compare
/// — has to ask first: a logical slot that was never installed names no hart,
/// and writing the CLINT entry for it either lands on a hart that is not
/// running this kernel or, past the array, on nothing at all.
pub(crate) fn hart_is_mapped(cpu: usize) -> bool {
    #[cfg(target_arch = "riscv64")]
    if cpu < MAX_CORES {
        return CPU_TO_HART[cpu].load(Ordering::Relaxed) != UNMAPPED_CPU;
    }
    false
}

/// Install the physical hart id ↔ logical CPU index pair for one hart.
/// Called once per running hart in `bootstrap`, before the scheduler exists.
pub(crate) fn record_hart_mapping(cpu_index: usize, hart_id: usize) {
    if cpu_index < MAX_CORES && hart_id < MAX_CORES {
        HART_TO_CPU[hart_id].store(cpu_index, Ordering::Relaxed);
        CPU_TO_HART[cpu_index].store(hart_id, Ordering::Relaxed);
    }
}

/// Physical `mhartid` of the current hart, needed by hardware targets whose
/// context/register index is the hart id rather than the logical CPU index.
#[inline]
pub(crate) extern "C" fn current_hart_id() -> usize {
    let id: usize;
    unsafe { core::arch::asm!("csrr {}, mhartid", out(reg) id, options(nostack)) };
    id
}
// See https://five-embeddev.com/riscv-priv-isa-manual/Priv-v1.12/machine.html#machine-status-registers-mstatus-and-mstatush
pub(crate) const MSTATUS_MIE: usize = 1 << 3;
pub(crate) const MSTATUS_MPIE: usize = 1 << 7;
pub(crate) const MSTATUS_MPP_MASK: usize = 0b11 << 11;
pub(crate) const MSTATUS_MPP_U: usize = 0b00 << 11;
pub(crate) const MSTATUS_MPP_S: usize = 0b01 << 11;
pub(crate) const MSTATUS_MPP_M: usize = 0b11 << 11;
/// `mstatus.FS` (bits 13..14): floating-point context status.
/// `0b01` = Initial: FP instructions are legal and the hardware tracks dirty
/// state from here. Every context that can run rv64gc user code must carry a
/// non-Off FS value, because the trap save/restore path itself uses `fsd`/`fld`.
pub(crate) const MSTATUS_FS_MASK: usize = 0b11 << 13;
pub(crate) const MSTATUS_FS_INITIAL: usize = 0b01 << 13;
pub(crate) const MIE_SSIE: usize = 1 << 1;
pub(crate) const MIE_MSIE: usize = 1 << 3;
pub(crate) const MIE_STIE: usize = 1 << 5;
pub(crate) const MIE_MTIE: usize = 1 << 7;
pub(crate) const MIE_SEIE: usize = 1 << 9;
pub(crate) const MIE_MEIE: usize = 1 << 11;

// FIXME: We don't need atomic here.
static mut PENDING_SWITCH_CONTEXT: [Cell<bool>; MAX_CORES] =
    [const { Cell::new(false) }; MAX_CORES];

#[inline]
pub(crate) extern "C" fn pend_switch_context() {
    if !sysirq::is_in_irq() {
        scheduler::relinquish_me();
        return;
    }
    let level = disable_local_irq_save();
    let id = current_cpu_id();
    unsafe { PENDING_SWITCH_CONTEXT[id].set(true) };
    unsafe { enable_local_irq_restore(level) };
}

#[inline]
pub(crate) extern "C" fn claim_switch_context() -> bool {
    let level = disable_local_irq_save();
    let id = current_cpu_id();
    let ok = unsafe { PENDING_SWITCH_CONTEXT[id].get() };
    unsafe { PENDING_SWITCH_CONTEXT[id].set(false) };
    unsafe { enable_local_irq_restore(level) };
    ok
}

#[inline]
pub(crate) extern "C" fn local_irq_enabled() -> bool {
    let x: usize;
    unsafe {
        core::arch::asm!("csrr {}, mstatus", out(reg) x,
                         options(nostack))
    };
    x & MSTATUS_MIE != 0
}

// Per-hart system stack size; arch_bootstrap! multiplies it by mhartid.
// Every hart runs `init()` on its slice before the scheduler exists, and the
// early boot path parses the device tree there (`parse_boot_dtb` ->
// `fdt_source::init` -> `flat_device_tree` iterators). A debug build's frames
// for that chain alone exceed 4 KiB, and a hart whose stack overruns its slice
// lands in the next hart's slice, silently corrupting both. 16 KiB leaves room
// for the debug frames; the smallest `.stack` region on a single-hart board is
// 0x6000 (esp32c6/c3), and 32 riscv64 harts need 0x80000, exactly the
// size of that board's `.stack` region.
//
// BlueOS rustc 1.96.0-dev (894b8c318 2026-10-14) still rejects this mul in
// the full kernel's module-level assembly without .option arch, +zmmul.
// Keep the scoped assembler option and the M-extension check below.
pub const BOOT_STACK_SIZE: usize = 0x4000;

// arch_bootstrap! emits a real mul, so a target
// without the M extension must fail the build instead of trapping at boot.
#[cfg(not(target_feature = "m"))]
compile_error!("arch_bootstrap! uses mul; this target lacks the M extension");

#[macro_export]
macro_rules! arch_bootstrap {
    ($stack_start:path, $stack_end:path, $cont: path) => {
        core::arch::naked_asm!(
            "csrci mstatus, 0x8",
            "la gp, __global_pointer$",
            "la sp, {stack_end}",
            "csrr t0, mhartid",
            ".option push",
            ".option arch, +zmmul",
            "li t1, {stack_size}",
            "mul t0, t0, t1",
            ".option pop",
            "sub sp, sp, t0",
            "call {bootstrap}",
            "la t0, {cont}",
            "jalr x0, t0, 0",
            stack_size = const $crate::arch::riscv::BOOT_STACK_SIZE,
            stack_end = sym $stack_end,
            bootstrap = sym $crate::arch::riscv::bootstrap,
            cont = sym $cont,
        );
    }
}

#[cfg(target_pointer_width = "64")]
#[macro_export]
macro_rules! rv_save_context_prologue {
    () => {
        "
        addi sp, sp, -{stack_size}
        sd ra, {ra}(sp)
        "
    };
}

#[cfg(target_pointer_width = "32")]
#[macro_export]
macro_rules! rv_save_context_prologue {
    () => {
        "
        addi sp, sp, -{stack_size}
        sw ra, {ra}(sp)
        "
    };
}

#[cfg(target_pointer_width = "64")]
#[macro_export]
macro_rules! rv_restore_context_epilogue {
    () => {
        "
        ld ra, {ra}(sp)
        addi sp, sp, {stack_size}
        "
    };
}

#[cfg(target_pointer_width = "32")]
#[macro_export]
macro_rules! rv_restore_context_epilogue {
    () => {
        "
        lw ra, {ra}(sp)
        addi sp, sp, {stack_size}
        "
    };
}

/// Trap entry: land on the kernel stack when the trap came from U-mode.
///
/// RISC-V has no hardware stack switch, and `sp` still points at the user stack
/// when the trap lands. The kernel publishes the current thread's kernel stack
/// top in `mscratch` while user code runs, and zero while it runs itself, so a
/// single `csrrw` swaps the two — and the value it loads into `sp` decides
/// whether to keep the swap. Branching on `sp` costs nothing: between the two
/// swaps `sp` is never dereferenced.
///
/// Empty on 32-bit targets, which have no user mode and no `mscratch` protocol;
/// their trap sequence stays byte-for-byte unchanged.
#[cfg(target_pointer_width = "64")]
#[macro_export]
macro_rules! rv_user_entry_swap {
    () => {
        "
        csrrw sp, mscratch, sp
        beqz sp, 90f
        j 91f
        90:
        csrrw sp, mscratch, sp
        91:
        "
    };
}

#[cfg(target_pointer_width = "32")]
#[macro_export]
macro_rules! rv_user_entry_swap {
    () => {
        ""
    };
}

/// Trap return: put the user stack back in `sp` and the kernel stack back in
/// `mscratch`.
///
/// Runs after the context was popped and `mscratch` was refilled from the
/// frame, so the same swap that undid the entry re-arms the next trap. `mret`
/// only changes privilege and jumps, so `sp` must already be the user stack
/// here and no register is left to stage it.
#[cfg(target_pointer_width = "64")]
#[macro_export]
macro_rules! rv_user_exit_swap {
    () => {
        "
        csrrw sp, mscratch, sp
        beqz sp, 92f
        j 93f
        92:
        csrrw sp, mscratch, sp
        93:
        "
    };
}

#[cfg(target_pointer_width = "32")]
#[macro_export]
macro_rules! rv_user_exit_swap {
    () => {
        ""
    };
}

macro_rules! clear_mstatus_mie {
    () => {
        "
        csrci mstatus, 0x8
        "
    };
}

macro_rules! set_mstatus_mie {
    () => {
        "
        csrsi mstatus, 0x8
        "
    };
}

#[cfg(target_pointer_width = "64")]
#[macro_export]
macro_rules! rv_restore_context {
    () => {
        "
        ld t0, {mstatus}(sp)
        csrw mstatus, t0
        .option push
        .option arch, +f, +d
        fld f0, {f0}(sp)
        fld f1, {f1}(sp)
        fld f2, {f2}(sp)
        fld f3, {f3}(sp)
        fld f4, {f4}(sp)
        fld f5, {f5}(sp)
        fld f6, {f6}(sp)
        fld f7, {f7}(sp)
        fld f8, {f8}(sp)
        fld f9, {f9}(sp)
        fld f10, {f10}(sp)
        fld f11, {f11}(sp)
        fld f12, {f12}(sp)
        fld f13, {f13}(sp)
        fld f14, {f14}(sp)
        fld f15, {f15}(sp)
        fld f16, {f16}(sp)
        fld f17, {f17}(sp)
        fld f18, {f18}(sp)
        fld f19, {f19}(sp)
        fld f20, {f20}(sp)
        fld f21, {f21}(sp)
        fld f22, {f22}(sp)
        fld f23, {f23}(sp)
        fld f24, {f24}(sp)
        fld f25, {f25}(sp)
        fld f26, {f26}(sp)
        fld f27, {f27}(sp)
        fld f28, {f28}(sp)
        fld f29, {f29}(sp)
        fld f30, {f30}(sp)
        fld f31, {f31}(sp)
        ld t0, {fcsr}(sp)
        fscsr t0
        .option pop
        ld t0, {mscratch}(sp)
        csrw mscratch, t0
        ld t0, {mepc}(sp)
        csrw  mepc, t0
        ld gp, {gp}(sp)
        ld tp, {tp}(sp)
        ld t0, {t0}(sp)
        ld t1, {t1}(sp)
        ld t2, {t2}(sp)
        ld t3, {t3}(sp)
        ld t4, {t4}(sp)
        ld t5, {t5}(sp)
        ld t6, {t6}(sp)
        ld a0, {a0}(sp)
        ld a1, {a1}(sp)
        ld a2, {a2}(sp)
        ld a3, {a3}(sp)
        ld a4, {a4}(sp)
        ld a5, {a5}(sp)
        ld a6, {a6}(sp)
        ld a7, {a7}(sp)
        ld fp, {fp}(sp)
        ld s1, {s1}(sp)
        ld s2, {s2}(sp)
        ld s3, {s3}(sp)
        ld s4, {s4}(sp)
        ld s5, {s5}(sp)
        ld s6, {s6}(sp)
        ld s7, {s7}(sp)
        ld s8, {s8}(sp)
        ld s9, {s9}(sp)
        ld s10, {s10}(sp)
        ld s11, {s11}(sp)
        "
    };
}

#[cfg(target_pointer_width = "32")]
#[macro_export]
macro_rules! rv_restore_context {
    () => {
        "
        lw t0, {mstatus}(sp)
        csrw mstatus, t0
        lw t0, {mscratch}(sp)
        csrw mscratch, t0
        lw t0, {mepc}(sp)
        csrw  mepc, t0
        lw gp, {gp}(sp)
        lw tp, {tp}(sp)
        lw t0, {t0}(sp)
        lw t1, {t1}(sp)
        lw t2, {t2}(sp)
        lw t3, {t3}(sp)
        lw t4, {t4}(sp)
        lw t5, {t5}(sp)
        lw t6, {t6}(sp)
        lw a0, {a0}(sp)
        lw a1, {a1}(sp)
        lw a2, {a2}(sp)
        lw a3, {a3}(sp)
        lw a4, {a4}(sp)
        lw a5, {a5}(sp)
        lw a6, {a6}(sp)
        lw a7, {a7}(sp)
        lw fp, {fp}(sp)
        lw s1, {s1}(sp)
        lw s2, {s2}(sp)
        lw s3, {s3}(sp)
        lw s4, {s4}(sp)
        lw s5, {s5}(sp)
        lw s6, {s6}(sp)
        lw s7, {s7}(sp)
        lw s8, {s8}(sp)
        lw s9, {s9}(sp)
        lw s10, {s10}(sp)
        lw s11, {s11}(sp)
        "
    };
}

#[cfg(target_pointer_width = "64")]
#[macro_export]
macro_rules! rv_save_context {
    () => {
        "
        sd gp, {gp}(sp)
        sd tp, {tp}(sp)
        sd t0, {t0}(sp)
        sd t1, {t1}(sp)
        sd t2, {t2}(sp)
        sd t3, {t3}(sp)
        sd t4, {t4}(sp)
        sd t5, {t5}(sp)
        sd t6, {t6}(sp)
        sd a0, {a0}(sp)
        sd a1, {a1}(sp)
        sd a2, {a2}(sp)
        sd a3, {a3}(sp)
        sd a4, {a4}(sp)
        sd a5, {a5}(sp)
        sd a6, {a6}(sp)
        sd a7, {a7}(sp)
        sd fp, {fp}(sp)
        sd s1, {s1}(sp)
        sd s2, {s2}(sp)
        sd s3, {s3}(sp)
        sd s4, {s4}(sp)
        sd s5, {s5}(sp)
        sd s6, {s6}(sp)
        sd s7, {s7}(sp)
        sd s8, {s8}(sp)
        sd s9, {s9}(sp)
        sd s10, {s10}(sp)
        sd s11, {s11}(sp)
        csrr t0, mepc
        sd t0, {mepc}(sp)
        csrr t0, mscratch
        sd t0, {mscratch}(sp)
        csrr t0, mstatus
        sd t0, {mstatus}(sp)
        .option push
        .option arch, +f, +d
        fsd f0, {f0}(sp)
        fsd f1, {f1}(sp)
        fsd f2, {f2}(sp)
        fsd f3, {f3}(sp)
        fsd f4, {f4}(sp)
        fsd f5, {f5}(sp)
        fsd f6, {f6}(sp)
        fsd f7, {f7}(sp)
        fsd f8, {f8}(sp)
        fsd f9, {f9}(sp)
        fsd f10, {f10}(sp)
        fsd f11, {f11}(sp)
        fsd f12, {f12}(sp)
        fsd f13, {f13}(sp)
        fsd f14, {f14}(sp)
        fsd f15, {f15}(sp)
        fsd f16, {f16}(sp)
        fsd f17, {f17}(sp)
        fsd f18, {f18}(sp)
        fsd f19, {f19}(sp)
        fsd f20, {f20}(sp)
        fsd f21, {f21}(sp)
        fsd f22, {f22}(sp)
        fsd f23, {f23}(sp)
        fsd f24, {f24}(sp)
        fsd f25, {f25}(sp)
        fsd f26, {f26}(sp)
        fsd f27, {f27}(sp)
        fsd f28, {f28}(sp)
        fsd f29, {f29}(sp)
        fsd f30, {f30}(sp)
        fsd f31, {f31}(sp)
        csrr t0, fcsr
        sd t0, {fcsr}(sp)
        .option pop
        // Clear `mscratch` once the user `sp` is safely in the frame: a
        // *synchronous* trap raised while handling this one (bad kernel
        // pointer, misaligned access) would otherwise still see the non-zero
        // value, mistake itself for a U-mode trap and switch onto the user
        // stack — writing the saved kernel context into user-writable memory.
        csrw mscratch, zero
        "
    };
}

#[cfg(target_pointer_width = "32")]
#[macro_export]
macro_rules! rv_save_context {
    () => {
        "
        sw gp, {gp}(sp)
        sw tp, {tp}(sp)
        sw t0, {t0}(sp)
        sw t1, {t1}(sp)
        sw t2, {t2}(sp)
        sw t3, {t3}(sp)
        sw t4, {t4}(sp)
        sw t5, {t5}(sp)
        sw t6, {t6}(sp)
        sw a0, {a0}(sp)
        sw a1, {a1}(sp)
        sw a2, {a2}(sp)
        sw a3, {a3}(sp)
        sw a4, {a4}(sp)
        sw a5, {a5}(sp)
        sw a6, {a6}(sp)
        sw a7, {a7}(sp)
        sw fp, {fp}(sp)
        sw s1, {s1}(sp)
        sw s2, {s2}(sp)
        sw s3, {s3}(sp)
        sw s4, {s4}(sp)
        sw s5, {s5}(sp)
        sw s6, {s6}(sp)
        sw s7, {s7}(sp)
        sw s8, {s8}(sp)
        sw s9, {s9}(sp)
        sw s10, {s10}(sp)
        sw s11, {s11}(sp)
        csrr t0, mepc
        sw t0, {mepc}(sp)
        csrr t0, mscratch
        sw t0, {mscratch}(sp)
        csrr t0, mstatus
        sw t0, {mstatus}(sp)
        csrw mscratch, zero
        "
    };
}

#[inline]
pub(crate) extern "C" fn disable_local_irq() {
    compiler_fence(Ordering::SeqCst);
    unsafe { core::arch::asm!(clear_mstatus_mie!(), options(nostack)) };
}

// `retire_me` calls this to bracket the RUNNING -> RETIRED transition, but on
// RISC-V it is a no-op: closing the IRQ window across a switch is only correct
// here when disable/enable are paired at the same call site (e.g.
// suspend_me_until() disables before the switch and re-enables after it
// returns). retire_me() cannot form such a pair, so the residual re-switch
// race during the RUNNING->RETIRED transition is instead blocked by the
// `preempt_count() != 0` early-return in might_switch_context()
// (arch/riscv/trap.rs) — kernel-b2 relies on disable_preempt for this window.
#[inline]
pub extern "C" fn disable_irq_when_retiring() {}

#[inline]
/// # Safety
/// No live execution lease may require IRQs to remain masked. Only architecture
/// entry/exit code may bypass the nesting-aware IRQ guard.
pub(crate) unsafe extern "C" fn enable_local_irq() {
    unsafe { core::arch::asm!(set_mstatus_mie!(), options(nostack)) };
    compiler_fence(Ordering::SeqCst);
}

#[inline]
pub(crate) extern "C" fn idle() {
    // Recheck for threads made runnable during the switch to idle.
    // Keep IRQs masked through WFI so an IRQ arriving after the check stays
    // pending. An individually enabled IRQ can wake WFI with MIE clear.
    let _irq = DisableInterruptGuard::new();
    if unlikely(scheduler::highest_ready_priority().is_some()) {
        return;
    }
    unsafe { core::arch::asm!("wfi", options(nostack)) };
}

#[inline]
pub(crate) extern "C" fn disable_local_irq_save() -> usize {
    compiler_fence(Ordering::SeqCst);
    let old: usize;
    unsafe {
        core::arch::asm!("csrrci {old}, mstatus, {bit}",
                         bit = const MSTATUS_MIE,
                         old = out(reg) old,
                         options(nostack),
        )
    };
    old
}

#[inline]
/// # Safety
/// Restore only a matching mask saved on this CPU, respecting live IRQ guards.
pub(crate) unsafe extern "C" fn enable_local_irq_restore(old: usize) {
    unsafe {
        core::arch::asm!("csrw mstatus, {old}", old = in(reg) old,
                         options(nostack))
    };
    compiler_fence(Ordering::SeqCst);
}

#[inline]
pub extern "C" fn current_sp() -> usize {
    let x: usize;
    unsafe { core::arch::asm!("mv {}, sp", out(reg) x, options(nostack, nomem)) };
    x
}

pub(crate) extern "C" fn ecall_switch_context_with_hook(hook: *mut ContextSwitchHookHolder) {
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a0") hook as usize,
            in("a7") NR_SWITCH,
            options(nostack),
        )
    }
}

#[inline(always)]
pub(crate) extern "C" fn switch_context_with_hook(hook: *mut ContextSwitchHookHolder) {
    ecall_switch_context_with_hook(hook)
}

#[inline(always)]
#[allow(clippy::empty_loop)]
pub(crate) extern "C" fn restore_context_with_hook(hook: *mut ContextSwitchHookHolder) -> ! {
    switch_context_with_hook(hook);
    unreachable!("Should have switched to another thread");
}

// This context is used when we are performing context switching in
// thread mode or in the first level ISR.
#[cfg_attr(target_pointer_width = "64", repr(C, align(16)))]
#[cfg_attr(target_pointer_width = "32", repr(C, align(8)))]
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct Context {
    pub ra: usize,
    pub mepc: usize,
    pub gp: usize,
    pub tp: usize,
    pub t0: usize,
    pub t1: usize,
    pub t2: usize,
    pub fp: usize,
    pub a0: usize,
    pub a1: usize,
    pub a2: usize,
    pub a3: usize,
    pub a4: usize,
    pub a5: usize,
    pub a6: usize,
    pub a7: usize,
    pub t3: usize,
    pub t4: usize,
    pub t5: usize,
    pub t6: usize,
    pub s1: usize,
    pub s2: usize,
    pub s3: usize,
    pub s4: usize,
    pub s5: usize,
    pub s6: usize,
    pub s7: usize,
    pub s8: usize,
    pub s9: usize,
    pub s10: usize,
    pub s11: usize,
    /// The trap-time value of `mscratch`.
    ///
    /// The kernel keeps `mscratch` pointing at the top of the current thread's
    /// kernel stack while user code runs, and at zero while the kernel itself
    /// runs. The trap entry swaps `sp` with it, so after the swap this CSR holds
    /// the interrupted **user** `sp` — which is what has to go back into `sp`
    /// before `mret`. Saving it in the frame is what makes that recoverable
    /// across a context switch.
    ///
    /// It reuses the slot that used to be pure alignment padding. With
    /// `mstatus` below the struct is 136 B on rv32 (8-aligned) and 272 B on
    /// rv64 (16-aligned, a whole number of 16-byte units, so `repr(C, align(16))`
    /// adds no hidden tail) and every `addi sp, sp, -{stack_size}` in the trap
    /// path keeps the stack aligned.
    pub mscratch: usize,
    /// `mstatus` as it was when the trap landed.
    ///
    /// `MPP` is the privilege `mret` returns to, and it is **global** hardware
    /// state, not thread state: the trap overwrites it, and a context switch
    /// between handler and return would otherwise carry the outgoing thread's
    /// privilege into the incoming one — a kernel thread resuming in U-mode on
    /// a user page table, or a user thread resuming in M-mode with no
    /// translation at all. Saving it in the frame is what makes the privilege
    /// part of the thread's context.
    ///
    /// The value is exactly what `mret` needs back: `MIE` cleared (hardware does
    /// that on trap), `MPIE` holding the pre-trap `MIE`, `MPP` holding the
    /// pre-trap privilege.
    pub mstatus: usize,
    /// Floating-point register file, saved/restored with every trap and
    /// context switch. The kernel is built soft-float, but U-mode rv64gc code
    /// executes FP instructions as soon as `mstatus.FS` is Initial, so the
    /// state must travel with the thread context and the signal frame.
    #[cfg(target_pointer_width = "64")]
    pub f: [u64; 32],
    /// Floating-point control and status register (`fcsr`).
    #[cfg(target_pointer_width = "64")]
    pub fcsr: u64,
}

#[repr(C, align(16))]
#[derive(Default, Debug)]
pub(crate) struct IsrContext {
    pub mstatus: usize,
    pub mcause: usize,
    pub mtval: usize,
    pub mepc: usize,
}

impl Context {
    #[inline]
    pub(crate) fn init(&mut self) -> &mut Self {
        self.gp = Self::__global_pointer();
        // First entry of a kernel thread: `mret` must land back in M-mode with
        // interrupts enabled (`mret` reloads `MIE` from `MPIE`).
        self.mstatus = MSTATUS_MPP_M | MSTATUS_MPIE | MSTATUS_FS_INITIAL;
        self
    }

    #[inline]
    pub(crate) fn __global_pointer() -> usize {
        let gp_val: usize;
        unsafe {
            core::arch::asm!("la {}, __global_pointer$", out(reg) gp_val,
                             options(nostack, nomem))
        }
        gp_val
    }

    // We are following C-ABI, since Rust ABI is not stabilized.
    // FIXME: rustc miscompiles it if inlined.
    #[inline(never)]
    pub(crate) fn set_return_address(&mut self, pc: usize) -> &mut Self {
        self.mepc = pc;
        self
    }

    #[inline(never)]
    pub(crate) fn set_arg(&mut self, index: usize, val: usize) -> &mut Self {
        match index {
            0 => self.a0 = val,
            1 => self.a1 = val,
            2 => self.a2 = val,
            3 => self.a3 = val,
            4 => self.a4 = val,
            5 => self.a5 = val,
            6 => self.a6 = val,
            7 => self.a7 = val,
            _ => {}
        }
        self
    }

    /// 32-bit boards have no MMU and no user-mode execution support. RV64's
    /// implementation lives in the `user` module and is re-exported above.
    #[cfg(not(target_arch = "riscv64"))]
    pub(crate) fn replace_current_user_image(&mut self, _entry: usize, _stack: usize) {
        unimplemented!("user image replacement is not supported on 32-bit RISC-V")
    }
}

/// RV32 entry: unchanged from the original — no DTB capture, no parameters,
/// so the generated code is byte-for-byte identical on 32-bit targets.
/// RV64's parameterised `bootstrap` lives in the `user` module (re-exported
/// above); both call the shared [`bootstrap_csr_setup`] below.
#[cfg(not(target_arch = "riscv64"))]
pub(crate) extern "C" fn bootstrap() {
    bootstrap_csr_setup();
}

/// Shared CSR setup, inlined into each `bootstrap` above. Kept as a separate
/// `#[inline(always)]` fn only to avoid duplicating the asm blocks; it emits
/// no stand-alone symbol and each caller gets the original instruction sequence.
#[inline(always)]
fn bootstrap_csr_setup() {
    // RV64's PMP window is opened by `user::bootstrap` before it calls here;
    // keeping it out of this shared helper leaves RV32's sequence untouched.
    #[cfg(has_mie)]
    unsafe {
        core::arch::asm!(
            "csrs mstatus, {mstatus}",
            "csrs mie, {mie}",
            mstatus = in(reg) MSTATUS_MPP_M | MSTATUS_MPIE | MSTATUS_FS_INITIAL,
            mie = in(reg) MIE_MTIE|MIE_MSIE|MIE_MEIE,
            options(nostack),
        )
    };
    #[cfg(not(has_mie))]
    unsafe {
        core::arch::asm!(
            "csrs mstatus, {mstatus}",
            mstatus = in(reg) MSTATUS_MPP_M | MSTATUS_MPIE | MSTATUS_FS_INITIAL,
            options(nostack),
        )
    };
}

pub(crate) extern "C" fn start_schedule(cont: extern "C" fn() -> !) {
    let current = crate::scheduler::current_thread_ref();
    current.reset_saved_sp();
    let sp = current.saved_sp();
    unsafe {
        core::arch::asm!(
            "li ra, 0",
            "mv sp, {sp}",
            "jalr x0, {cont}, 0",
            sp = in(reg) sp,
            cont = in(reg) cont,
            options(noreturn),
        )
    }
}

/// Dense logical CPU index used to index per-CPU scheduler/IRQ tables.
///
/// On RV64 this translates `mhartid` through the map installed by `bootstrap`
/// (so sparse or reordered device-tree hart ids still land in `0..cpu_count()`).
/// Before the map exists, or on RV32, the raw hart id is returned unchanged.
#[inline(always)]
pub(crate) extern "C" fn current_cpu_id() -> usize {
    let hart = current_hart_id();
    #[cfg(target_arch = "riscv64")]
    if hart < MAX_CORES {
        let cpu = HART_TO_CPU[hart].load(Ordering::Relaxed);
        if cpu != UNMAPPED_CPU {
            return cpu;
        }
    }
    hart
}

/// Physical hart id for a logical CPU index, used when addressing hardware
/// (CLINT `mtimecmp`, PLIC contexts, MSIP IPI registers).
#[inline]
pub(crate) fn hart_id_for_cpu(cpu_index: usize) -> usize {
    #[cfg(target_arch = "riscv64")]
    if cpu_index < MAX_CORES {
        let hart = CPU_TO_HART[cpu_index].load(Ordering::Relaxed);
        if hart != UNMAPPED_CPU {
            return hart;
        }
    }
    cpu_index
}

/// Cross-arch `arch::switch_user_address_space` stub for 32-bit RISC-V. Those
/// boards run M-mode only (no MMU, no user processes), so there is nothing to
/// switch. The function exists for ABI uniformity so the scheduler needs no
/// `#[cfg]`; both args are always `None`.
#[cfg(not(target_arch = "riscv64"))]
#[inline]
pub(crate) fn switch_user_address_space(
    _prev: Option<PhysicalAddress>,
    _next: Option<PhysicalAddress>,
) {
}

#[unsafe(naked)]
pub(crate) extern "C" fn switch_stack(
    to_sp: usize,
    cont: extern "C" fn(sp: usize, old_sp: usize),
) -> ! {
    unsafe {
        core::arch::naked_asm!(
            "
            mv t0, a1
            mv a1, sp
            mv sp, a0
            jalr x0, t0, 0
            "
        )
    }
}

pub(crate) extern "C" fn send_ipi(cpu: usize) {
    boards::send_ipi(hart_id_for_cpu(cpu));
}
