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

use super::{
    claim_switch_context, disable_local_irq, enable_local_irq, Context, IsrContext, NR_SWITCH,
};
use crate::{
    arch,
    boards::clear_ipi,
    debug,
    irq::{enter_irq, leave_irq},
    rv_restore_context, rv_restore_context_epilogue, rv_save_context, rv_save_context_prologue,
    rv_user_entry_swap, rv_user_exit_swap, scheduler,
    scheduler::ContextSwitchHookHolder,
    support::sideeffect,
    syscalls::{dispatch_syscall, Context as ScContext},
    thread,
    thread::Thread,
    types::Arc,
};
use core::{
    mem::offset_of,
    sync::atomic::{compiler_fence, fence, Ordering},
};

pub(crate) const INTERRUPT_MASK: usize = 1usize << (usize::BITS - 1);
pub(crate) const TIMER_INT: usize = INTERRUPT_MASK | 0x7;
pub(crate) const EXTERN_INT: usize = INTERRUPT_MASK | 0xB;
pub(crate) const ECALL: usize = 0xB;
/// `ecall` raised by **U-mode** user code (cause 8).
///
/// Causes 8/9/11 are the U/S/M flavours of the same instruction. The kernel runs
/// in M-mode, but the syscalls that matter come from user processes, so matching
/// only cause 11 would drop every user syscall into the catch-all arm.
pub(crate) const ECALL_FROM_U: usize = 8;
pub(crate) const MSI: usize = INTERRUPT_MASK | 0x3;

/// Human-readable name for an exception cause, for the fatal-trap report.
///
/// Only the causes this kernel can actually take are named; anything else is
/// reported numerically, which is still enough to look the cause up.
fn exception_name(cause: usize) -> &'static str {
    match cause {
        0 => "instruction address misaligned",
        1 => "instruction access fault",
        2 => "illegal instruction",
        3 => "breakpoint",
        4 => "load address misaligned",
        5 => "load access fault",
        6 => "store/AMO address misaligned",
        7 => "store/AMO access fault",
        8 | 11 => "environment call",
        9 => "environment call from S-mode",
        12 => "instruction page fault",
        13 => "load page fault",
        15 => "store/AMO page fault",
        _ => "unknown exception",
    }
}

type ContextSwitcher = extern "C" fn(hook: &mut ContextSwitchHookHolder, old_sp: usize) -> usize;
#[unsafe(naked)]
extern "C" fn switch_stack_with_hook(
    hook: &mut ContextSwitchHookHolder,
    old_sp: usize,
    to_sp: usize,
    ra: usize,
    switcher: ContextSwitcher,
) -> ! {
    unsafe { core::arch::naked_asm!("mv sp, a2", "mv ra, a3", "jalr x0, a4, 0") }
}

// trap_handler decides whether nested interrupt is allowed.
#[cfg(target_pointer_width = "64")]
#[rustc_align(4)]
#[unsafe(link_section = ".trap.handler")]
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn trap_entry() {
    core::arch::naked_asm!(
        concat!(
            // Get onto a kernel stack before touching memory when the trap came
            // from U-mode: `rv_save_context_prologue!` stores at the *current*
            // `sp`, which is safe for an M-mode trap (a thread stack) but fatal
            // for a U-mode one, where it would be the user stack.
            rv_user_entry_swap!(),
            rv_save_context_prologue!(),
            rv_save_context!(),
            "
            .option push
            .option norelax
            la gp, __global_pointer$
            .option pop
            mv s1, sp
            csrr s2, mcause
            csrr s3, mtval
            call {enter_irq}
            mv a0, s1
            mv a1, s2
            mv a2, s3
            auipc a3, 0
            addi a3, a3, 14 // Get the address of instruction which is after calling handle_trap.
            call {handle_trap}
            mv sp, a0
            call {leave_irq}
            ",
            rv_restore_context!(),
            rv_restore_context_epilogue!(),
            // Undo the entry swap: `mscratch` was just refilled from the frame
            // (user `sp`, or zero for a kernel thread), so this restores `sp`
            // and re-arms the next trap in one step.
            rv_user_exit_swap!(),
            "
            mret
            "
        ),
        enter_irq = sym enter_irq,
        leave_irq = sym leave_irq,
        handle_trap = sym handle_trap,
        ra = const offset_of!(Context, ra),
        stack_size = const core::mem::size_of::<Context>(),
        gp = const offset_of!(Context, gp),
        tp = const offset_of!(Context, tp),
        t0 = const offset_of!(Context, t0),
        t1 = const offset_of!(Context, t1),
        t2 = const offset_of!(Context, t2),
        t3 = const offset_of!(Context, t3),
        t4 = const offset_of!(Context, t4),
        t5 = const offset_of!(Context, t5),
        t6 = const offset_of!(Context, t6),
        a0 = const offset_of!(Context, a0),
        a1 = const offset_of!(Context, a1),
        a2 = const offset_of!(Context, a2),
        a3 = const offset_of!(Context, a3),
        a4 = const offset_of!(Context, a4),
        a5 = const offset_of!(Context, a5),
        a6 = const offset_of!(Context, a6),
        a7 = const offset_of!(Context, a7),
        fp = const offset_of!(Context, fp),
        s1 = const offset_of!(Context, s1),
        s2 = const offset_of!(Context, s2),
        s3 = const offset_of!(Context, s3),
        s4 = const offset_of!(Context, s4),
        s5 = const offset_of!(Context, s5),
        s6 = const offset_of!(Context, s6),
        s7 = const offset_of!(Context, s7),
        s8 = const offset_of!(Context, s8),
        s9 = const offset_of!(Context, s9),
        s10 = const offset_of!(Context, s10),
        s11 = const offset_of!(Context, s11),
        mepc = const offset_of!(Context, mepc),
        mscratch = const offset_of!(Context, mscratch),
        mstatus = const offset_of!(Context, mstatus),
        f0 = const offset_of!(Context, f),
        f1 = const offset_of!(Context, f) + 8,
        f2 = const offset_of!(Context, f) + 16,
        f3 = const offset_of!(Context, f) + 24,
        f4 = const offset_of!(Context, f) + 32,
        f5 = const offset_of!(Context, f) + 40,
        f6 = const offset_of!(Context, f) + 48,
        f7 = const offset_of!(Context, f) + 56,
        f8 = const offset_of!(Context, f) + 64,
        f9 = const offset_of!(Context, f) + 72,
        f10 = const offset_of!(Context, f) + 80,
        f11 = const offset_of!(Context, f) + 88,
        f12 = const offset_of!(Context, f) + 96,
        f13 = const offset_of!(Context, f) + 104,
        f14 = const offset_of!(Context, f) + 112,
        f15 = const offset_of!(Context, f) + 120,
        f16 = const offset_of!(Context, f) + 128,
        f17 = const offset_of!(Context, f) + 136,
        f18 = const offset_of!(Context, f) + 144,
        f19 = const offset_of!(Context, f) + 152,
        f20 = const offset_of!(Context, f) + 160,
        f21 = const offset_of!(Context, f) + 168,
        f22 = const offset_of!(Context, f) + 176,
        f23 = const offset_of!(Context, f) + 184,
        f24 = const offset_of!(Context, f) + 192,
        f25 = const offset_of!(Context, f) + 200,
        f26 = const offset_of!(Context, f) + 208,
        f27 = const offset_of!(Context, f) + 216,
        f28 = const offset_of!(Context, f) + 224,
        f29 = const offset_of!(Context, f) + 232,
        f30 = const offset_of!(Context, f) + 240,
        f31 = const offset_of!(Context, f) + 248,
        fcsr = const offset_of!(Context, fcsr),
    )
}

#[cfg(target_pointer_width = "32")]
#[rustc_align(4)]
#[unsafe(link_section = ".trap.handler")]
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn trap_entry() {
    core::arch::naked_asm!(
        concat!(
            // Get onto a kernel stack before touching memory when the trap came
            // from U-mode: `rv_save_context_prologue!` stores at the *current*
            // `sp`, which is safe for an M-mode trap (a thread stack) but fatal
            // for a U-mode one, where it would be the user stack.
            rv_user_entry_swap!(),
            rv_save_context_prologue!(),
            rv_save_context!(),
            "
            .option push
            .option norelax
            la gp, __global_pointer$
            .option pop
            mv s1, sp
            csrr s2, mcause
            csrr s3, mtval
            call {enter_irq}
            mv a0, s1
            mv a1, s2
            mv a2, s3
            auipc a3, 0
            addi a3, a3, 14 // Get the address of instruction which is after calling handle_trap.
            call {handle_trap}
            mv sp, a0
            call {leave_irq}
            ",
            rv_restore_context!(),
            rv_restore_context_epilogue!(),
            // Undo the entry swap: `mscratch` was just refilled from the frame
            // (user `sp`, or zero for a kernel thread), so this restores `sp`
            // and re-arms the next trap in one step.
            rv_user_exit_swap!(),
            "
            mret
            "
        ),
        enter_irq = sym enter_irq,
        leave_irq = sym leave_irq,
        handle_trap = sym handle_trap,
        ra = const offset_of!(Context, ra),
        stack_size = const core::mem::size_of::<Context>(),
        gp = const offset_of!(Context, gp),
        tp = const offset_of!(Context, tp),
        t0 = const offset_of!(Context, t0),
        t1 = const offset_of!(Context, t1),
        t2 = const offset_of!(Context, t2),
        t3 = const offset_of!(Context, t3),
        t4 = const offset_of!(Context, t4),
        t5 = const offset_of!(Context, t5),
        t6 = const offset_of!(Context, t6),
        a0 = const offset_of!(Context, a0),
        a1 = const offset_of!(Context, a1),
        a2 = const offset_of!(Context, a2),
        a3 = const offset_of!(Context, a3),
        a4 = const offset_of!(Context, a4),
        a5 = const offset_of!(Context, a5),
        a6 = const offset_of!(Context, a6),
        a7 = const offset_of!(Context, a7),
        fp = const offset_of!(Context, fp),
        s1 = const offset_of!(Context, s1),
        s2 = const offset_of!(Context, s2),
        s3 = const offset_of!(Context, s3),
        s4 = const offset_of!(Context, s4),
        s5 = const offset_of!(Context, s5),
        s6 = const offset_of!(Context, s6),
        s7 = const offset_of!(Context, s7),
        s8 = const offset_of!(Context, s8),
        s9 = const offset_of!(Context, s9),
        s10 = const offset_of!(Context, s10),
        s11 = const offset_of!(Context, s11),
        mepc = const offset_of!(Context, mepc),
        mscratch = const offset_of!(Context, mscratch),
        mstatus = const offset_of!(Context, mstatus),
        fcsr = const offset_of!(Context, fcsr),
    )
}

#[derive(Default, Debug)]
#[must_use]
struct SyscallGuard {
    isr_ctx: IsrContext,
}

impl SyscallGuard {
    pub fn new() -> Self {
        let mut g = Self::default();
        unsafe {
            core::arch::asm!(
                "fence rw, rw",
                "csrr {mstatus}, mstatus",
                "csrr {mcause}, mcause",
                "csrr {mtval}, mtval",
                "csrr {mepc}, mepc",
                mstatus = out(reg) g.isr_ctx.mstatus,
                mcause = out(reg) g.isr_ctx.mcause,
                mtval = out(reg) g.isr_ctx.mtval,
                mepc = out(reg) g.isr_ctx.mepc,
            )
        }
        compiler_fence(Ordering::SeqCst);
        leave_irq();
        unsafe { enable_local_irq() };
        g
    }
}

impl Drop for SyscallGuard {
    fn drop(&mut self) {
        disable_local_irq();
        enter_irq();
        compiler_fence(Ordering::SeqCst);
        unsafe {
            core::arch::asm!(
                "csrw mstatus, {mstatus}",
                "csrw mcause, {mcause}",
                "csrw mtval, {mtval}",
                "csrw mepc, {mepc}",
                mstatus = in(reg) self.isr_ctx.mstatus,
                mcause = in(reg) self.isr_ctx.mcause,
                mtval = in(reg) self.isr_ctx.mtval,
                mepc = in(reg) self.isr_ctx.mepc,
            )
        }
    }
}

extern "C" fn handle_switch(hook: &mut ContextSwitchHookHolder, old_sp: usize) -> usize {
    scheduler::save_context_finish_hook(hook, old_sp)
}

fn handle_ecall_switch(from: &Context, ra: usize) -> usize {
    let hook_ptr = from.a0 as *mut ContextSwitchHookHolder;
    debug_assert!(!hook_ptr.is_null());
    let hook = unsafe { &mut *hook_ptr };
    let next_saved_sp = scheduler::spin_until_ready_to_run(unsafe { hook.next_thread() });
    let old_sp = from as *const _ as usize;
    switch_stack_with_hook(hook, old_sp, next_saved_sp, ra, handle_switch)
}

#[inline(never)]
extern "C" fn handle_ecall(ctx: &mut Context, cont: usize) -> usize {
    let sp = ctx as *const _ as usize;
    // `ecall` is a 32-bit instruction even when the C extension is present:
    // the compressed encoding space has `c.ebreak` but no `c.ecall` (see the
    // RISC-V opcode tables, `rv_c`). Both the kernel's `NR_SWITCH` wrapper and
    // user syscall stubs therefore trap on a 4-byte `ecall` (which may sit at
    // a 2-byte-aligned PC among compressed instructions) and must resume at
    // `mepc + 4`. Do not "generalize" this to +2/+4 by decoding the opcode at
    // `mepc`: M-mode is untranslated, so a user VA is not the kernel physical
    // address of that instruction. If a future extension adds a compressed
    // call instruction, obtain its length from trap metadata or a translated
    // read of the interrupted page instead of dereferencing `mepc` directly.
    ctx.mepc += 4;
    if ctx.a7 == NR_SWITCH {
        // `NR_SWITCH` is the scheduler's private ecall, not a syscall: `a0` is
        // read as a *kernel* pointer to a `ContextSwitchHookHolder` and
        // dereferenced. It is only ever raised from M-mode. A user process can
        // set `a7` to anything, so honouring it would turn `a0` into an
        // arbitrary kernel read/write primitive picked by user code — refuse it.
        #[cfg(target_arch = "riscv64")]
        if arch::previous_privilege() == super::MSTATUS_MPP_U {
            crate::kearly_println!(
                "[C#{}:0x{:x}] user process attempted the kernel-private NR_SWITCH ecall — EPERM",
                arch::current_cpu_id(),
                Thread::id(scheduler::current_thread_ref())
            );
            ctx.a0 = (-(libc::EPERM as isize)) as usize;
            return sp;
        }
        return handle_ecall_switch(ctx, cont);
    }
    #[cfg(target_arch = "riscv64")]
    if ctx.a7 == blueos_header::syscalls::NR::ExitThread as usize
        && arch::previous_privilege() == super::MSTATUS_MPP_U
    {
        // Run the user-mode cleanup callback on the thread's separate exit
        // stack before actually retiring it. The kernel cannot call a user
        // function from M-mode, so redirect the trap frame to the user
        // trampoline once; its second ExitThread finds no pending cleanup and
        // falls through to the normal retire path.
        let current = scheduler::current_thread_ref();
        let pending = current.lock().take_user_exit();
        if let Some((trampoline, cleanup, cleanup_arg, exit_sp)) = pending {
            let status = ctx.a0;
            ctx.mepc = trampoline;
            ctx.a0 = cleanup;
            ctx.a1 = cleanup_arg;
            ctx.a2 = status;
            ctx.a3 = 1;
            ctx.ra = 0;
            ctx.mscratch = exit_sp;
            compiler_fence(Ordering::SeqCst);
            return sp;
        }
    }
    {
        compiler_fence(Ordering::SeqCst);
        // `ExitThread` now declares its status argument
        // (`exit_thread(status: c_int)`), so the handler consumes `a0`
        // itself; this line only exists because the boot-time checker greps
        // the status out of the serial log, and it has to be emitted before
        // the thread retires.
        #[cfg(target_arch = "riscv64")]
        if ctx.a7 == blueos_header::syscalls::NR::ExitThread as usize
            && arch::previous_privilege() == super::MSTATUS_MPP_U
        {
            log::info!("user thread exiting with status {:#x}", ctx.a0);
        }
        #[cfg(target_arch = "riscv64")]
        if is_signal_return(ctx.a7) && arch::previous_privilege() == super::MSTATUS_MPP_U {
            match crate::process::restore_signal_frame(ctx) {
                Ok(()) => {
                    compiler_fence(Ordering::SeqCst);
                    return sp;
                }
                Err(e) => {
                    log::warn!("rt_sigreturn failed: errno {}", e);
                    ctx.a0 = (-(e as isize)) as usize;
                }
            }
        }
        let scg = SyscallGuard::new();
        let sc = ScContext {
            nr: ctx.a7,
            args: [ctx.a0, ctx.a1, ctx.a2, ctx.a3, ctx.a4, ctx.a5],
        };
        ctx.a0 = dispatch_syscall(&sc);
        compiler_fence(Ordering::SeqCst);
    }
    sp
}

/// Is this syscall number `rt_sigreturn` on the table this kernel was built for?
///
/// The return has to be recognised here rather than in the dispatch table: it
/// rewrites the trap frame the handler will return through, so it needs `&mut
/// ctx`, which no `handle_context` has. The RESTORER is chosen by whoever
/// installed the handler, and on the Linux ABI it is a Linux number the BlueOS
/// table does not know — hence the two spellings.
#[cfg(target_arch = "riscv64")]
#[inline]
fn is_signal_return(nr: usize) -> bool {
    #[cfg(syscall_mode = "linux_abi")]
    {
        // `__NR_rt_sigreturn`, asm-generic numbering.
        nr == 139
    }
    #[cfg(not(syscall_mode = "linux_abi"))]
    {
        nr == blueos_header::syscalls::NR::RtSigReturn as usize
    }
}

// FIXME: We have added too much complexity switching the stack, we should use
// another way to switch context on RV.
fn might_switch_context(from: &Context, ra: usize) -> usize {
    let old_sp = from as *const _ as usize;
    if !claim_switch_context() {
        return old_sp;
    }
    let old = scheduler::current_thread_ref();
    if old.preempt_count() != 0 {
        return old_sp;
    }
    // MUST check RETIRED before calling next_preferred_thread(), because
    // next_preferred_thread() dequeues a thread from the ready queue.  If we
    // returned after dequeueing, that thread would be orphaned (removed from
    // the ready queue but never scheduled).
    //
    // A thread can reach RETIRED state here when retire_me() sets the state
    // to RETIRED then a timer/PLIC interrupt fires before the ecall that
    // performs the actual switch.  Preemption is disabled inside retire_me()
    // so the preempt_count guard above normally catches this; this check
    // handles the residual case (e.g. a stale PENDING_SWITCH_CONTEXT bit).
    // retire_me()'s own ecall will do the cleanup — skip the switch here.
    if old.state() == thread::RETIRED {
        return old_sp;
    }
    let Some(next) =
        scheduler::next_preferred_thread(old.priority(), scheduler::PreferMode::StrictHigher)
    else {
        return old_sp;
    };
    debug_assert_eq!(next.state(), thread::READY);
    debug_assert_ne!(Thread::id(old), Thread::id(&next));
    let mut hook = ContextSwitchHookHolder::new(next);
    if Thread::id(old) == Thread::id(scheduler::current_idle_thread_ref()) {
        let res = old.transfer_state(thread::RUNNING, thread::READY);
        debug_assert_eq!(res, Ok(()));
    } else {
        let res = scheduler::queue_ready_thread(thread::RUNNING, unsafe { Arc::clone_from(old) });
        debug_assert_eq!(res, Ok(()));
    };
    let next_saved_sp = scheduler::spin_until_ready_to_run(unsafe { hook.next_thread() });
    switch_stack_with_hook(&mut hook, old_sp, next_saved_sp, ra, handle_switch)
}

extern "C" fn handle_trap(ctx: &mut Context, mcause: usize, mtval: usize, cont: usize) -> usize {
    debug_assert!(!super::local_irq_enabled());
    let sp = ctx as *const _ as usize;

    // Every U-mode return path has to be told two things before it restores
    // the saved context: whether the thread group is being ended, and whether
    // a signal is waiting.  Both answers come from one process handle, so this
    // is one call, not two lookups — see `process::deliver_on_return`.
    #[cfg(target_arch = "riscv64")]
    fn arm_after_user_arm(ctx: &mut Context, sp: usize) -> usize {
        crate::process::deliver_on_return(ctx);
        sp
    }
    #[cfg(not(target_arch = "riscv64"))]
    fn arm_after_user_arm(_ctx: &mut Context, sp: usize) -> usize {
        sp
    }

    /// Every exit from this handler comes through here.
    ///
    /// Another hart may have invalidated a translation this one still holds;
    /// M-mode code is never translated, so the return to U-mode is the last
    /// moment that can matter, and this is the last moment before it.
    #[cfg(target_arch = "riscv64")]
    fn leave_trap(sp: usize) -> usize {
        super::tlb::flush_if_stale();
        sp
    }
    #[cfg(not(target_arch = "riscv64"))]
    fn leave_trap(sp: usize) -> usize {
        sp
    }

    let resumed = match mcause & (INTERRUPT_MASK | 0x3f) {
        #[cfg(has_plic)]
        EXTERN_INT => {
            use crate::boards::handle_plic_irq;
            handle_plic_irq(ctx, mcause, mtval);
            might_switch_context(ctx, cont)
        }
        #[cfg(has_mtime)]
        TIMER_INT => {
            crate::time::handle_clock_interrupt();
            let result = might_switch_context(ctx, cont);
            // A signal can arrive from another CPU/process while this thread
            // runs in U-mode without making any syscall (a pure compute loop
            // never reaches the ecall arm). Check pending signals when the
            // tick returns to the same context, mirroring the ecall arm. If
            // the tick switched us out `result` names another thread's saved
            // stack, so inject nothing into it.
            if result == sp {
                arm_after_user_arm(ctx, result)
            } else {
                result
            }
        }
        // Cause 11 (M-mode) and cause 8 (U-mode) are both `ecall`; a user
        // process raising a syscall arrives as the latter.
        ECALL | ECALL_FROM_U => {
            let result = handle_ecall(ctx, cont);
            // `handle_ecall` returns our own context address when we are the
            // thread that resumes, and the *next* thread's saved stack pointer
            // when it switched us out (`NR_SWITCH`). In the switched case `ctx`
            // belongs to a thread that may already be retired and whose stack
            // another thread is now using, so injecting a signal frame into it
            // would corrupt that thread's stack — skip the check entirely.
            if result == sp {
                arm_after_user_arm(ctx, result)
            } else {
                result
            }
        }
        // --- Copy-on-write store fault (mcause 15) on a present RO page.
        // Fork stripped W from every RW page in both parent and child tables;
        // the first writer hits a store access fault (R=1 W=0 present-page),
        // which `try_handle_user_store_fault` repairs by copying the frame and
        // flipping W back.  If it says "no" (not a COW page, not present, COW
        // not initialised), fall through to the fatal arm below.
        #[cfg(target_arch = "riscv64")]
        _ if (mcause & 0x3f) == 15
            && arch::previous_privilege() == super::MSTATUS_MPP_U
            && crate::mm::cow::try_handle_user_store_fault(mtval) =>
        {
            // Fault fixed; `mepc` still points at the faulting instruction
            // and we'll return from `handle_trap` normally so the hart retries.
            sp
        }
        // Every remaining synchronous exception from U-mode is fatal to the
        // *process*, never to the kernel. This is deliberately a whitelist of
        // kernel-fatal cases rather than a blacklist of "known user faults":
        // an illegal instruction (2), a misaligned fetch/load/store (0/4/6),
        // an S-mode ecall (9), or a future cause number must all reach the
        // same retire path. Otherwise one unprivileged `csrr` of a kernel-only
        // CSR or a misaligned AMO would panic the whole machine.
        //
        // Interrupts have the high bit set and are handled above (or fall
        // through to the fatal arm below); `ecall` has its own arm before this
        // one.  A few page faults are reparable — demand paging (mcause 12/13
        // with an anonymous VMA) and copy-on-write (its own arm above) run
        // first.  Whatever is left gets one last shot through a registered
        // signal handler before the process is retired.
        #[cfg(target_arch = "riscv64")]
        _ if mcause & INTERRUPT_MASK == 0 && arch::previous_privilege() == super::MSTATUS_MPP_U => {
            // A fatal user fault is reported to `wait4` like a signal death:
            // misaligned fetch/load/store -> SIGBUS (7), illegal instruction
            // -> SIGILL (4), everything else (access faults, protection
            // faults, unmapped page faults, OOM demand paging) -> SIGSEGV (11).
            let fatal_signal: u32 = match mcause & 0x3f {
                0 | 4 | 6 => 7,
                2 => 4,
                _ => 11,
            };
            // --- Demand paging: absent-page fault inside a VMA the kernel can
            // repair. mcause 12 = instruction page fault, 13 = load page
            // fault, 15 = store/AMO page fault (14 is reserved, so a store is
            // not 13).  All arrive here with mtval = faulting VA.
            // Two kinds qualify: an anonymous VMA, whose frame is allocated and
            // zeroed here, and a device VMA, whose leaf is installed over the
            // physical page the device already owns.  Anything else (a guard
            // page, a mapping with no backing yet) falls through to the fatal
            // arm.
            let cause = mcause & 0x3f;
            if cause == 12 || cause == 13 || cause == 15 {
                let fault_va = mtval;
                let thread = scheduler::current_thread_ref();
                use crate::mm::MemFlags;
                // One sample at a time, one fault at a time: four harts fault
                // during boot, and their stages must not add up into one
                // number. See `mm::fault_probe`.
                let sampled = crate::mm::fault_probe::begin_fault();
                if sampled {
                    // Prices the counter before anything is priced with it: two
                    // reads with no work in between.
                    crate::mm::fault_probe::sample_overhead();
                }
                // Priced separately from the repair below: this is the lookup
                // every fault pays before the kernel knows whether it can be
                // repaired at all.
                let resolved = {
                    let _find = crate::mm::fault_probe::Probe::begin(
                        crate::mm::fault_probe::Stage::FindVma,
                    );
                    thread.process().and_then(|proc| {
                        proc.address_space()
                            .find_containing(fault_va)
                            .map(|vma| (proc, vma))
                    })
                };
                if let Some((proc, vma)) = resolved
                    && (vma.flags().contains(MemFlags::ANONYMOUS) || vma.backing().is_device())
                {
                    // Only a missing leaf is repairable here, and only when the
                    // VMA grants the access that faulted: a store into a
                    // read-only VMA (`mprotect(PROT_READ)`, `mmap(PROT_READ)`)
                    // is a protection fault, and installing a fresh zero frame
                    // over the live leaf would lose the page and leak frames.
                    let permitted = match cause {
                        15 => vma.flags().contains(MemFlags::WRITE),
                        13 => vma.flags().contains(MemFlags::READ),
                        12 => vma.flags().contains(MemFlags::EXECUTE),
                        _ => false,
                    };
                    if permitted {
                        if proc.address_space().demand_page(fault_va, vma) {
                            // Repaired — `mepc` still points at the faulting
                            // instruction and the hart retries on return.
                            if sampled {
                                crate::mm::fault_probe::end_fault();
                            }
                            return leave_trap(sp);
                        }
                        if sampled {
                            crate::mm::fault_probe::abandon_fault();
                        }
                        // OOM — fall through and kill.
                        crate::kearly_println!(
                            "[C#{}:0x{:x}] demand paging OOM at pc=0x{:x} va=0x{:x}",
                            arch::current_cpu_id(),
                            Thread::id(scheduler::current_thread_ref()),
                            ctx.mepc,
                            fault_va,
                        );
                        scheduler::current_thread_ref().set_term_signal(fatal_signal);
                        scheduler::retire_me();
                    }
                }
                if sampled {
                    // No VMA, or one that does not grant this access: the
                    // sample saw only a prefix of the work and is returned
                    // unrecorded rather than dragging the means down.
                    crate::mm::fault_probe::abandon_fault();
                }
            }
            // --- Last-ditch: fatal fault.  Try a registered signal handler
            // before committing to kill.  Only the crashy fault classes get a
            // shot — misaligned fetch/store are genuinely kernel bugs we want
            // to catch loud, and ecall/S-mode syscalls already dispatch above.
            {
                use crate::process::try_inject_signal;
                if try_inject_signal(ctx) {
                    // Handler injected; normal trap exit runs and we'll retry.
                    return leave_trap(arm_after_user_arm(ctx, sp));
                }
            }
            crate::kearly_println!(
                "[C#{}:0x{:x}] user {} at pc=0x{:x} addr=0x{:x} (mcause 0x{:x}) — killing process",
                arch::current_cpu_id(),
                Thread::id(scheduler::current_thread_ref()),
                exception_name(mcause & 0x3f),
                ctx.mepc,
                mtval,
                mcause & 0x3f
            );
            scheduler::current_thread_ref().set_term_signal(fatal_signal);
            scheduler::retire_me();
        }
        // For waking up from wfi.
        MSI => {
            clear_ipi(arch::current_hart_id());
            sp
        }
        #[cfg(not(has_plic))]
        _ if mcause & 0x8000_0000 != 0 => {
            use crate::boards::handle_intc_irq;
            // esp32c3 has another external interrupt number
            handle_intc_irq(ctx, mcause, mtval);
            might_switch_context(ctx, cont)
        }
        // Anything not handled above is a kernel bug (or a fault taken in
        // M-mode, where no process can be blamed). Report what the hardware
        // says and stop, rather than spinning silently: a `loop {}` here means
        // a QEMU run that hangs with no console output at all.
        _ => {
            let t = scheduler::current_thread_ref();
            let mstatus: usize;
            // Read MPP directly on both RV32 and RV64; the U-mode helper is
            // compiled only for RV64.
            unsafe {
                core::arch::asm!("csrr {}, mstatus", out(reg) mstatus,
                                 options(nostack, nomem))
            };
            crate::kearly_println!(
                "[C#{}:0x{:x}] fatal trap: {} (mcause 0x{:x}, mtval 0x{:x}) at pc=0x{:x}, MPP={:x}",
                super::current_cpu_id(),
                Thread::id(t),
                if mcause & INTERRUPT_MASK != 0 {
                    "interrupt"
                } else {
                    exception_name(mcause & 0x3f)
                },
                mcause,
                mtval,
                ctx.mepc,
                (mstatus & super::MSTATUS_MPP_MASK) >> 11,
            );
            // A fault that reaches here is either taken in M-mode (a kernel
            // defect) or an interrupt without a handler. Unknown U-mode
            // synchronous exceptions were retired by the arm above.
            panic!("unhandled trap on CPU {}", super::current_cpu_id());
        }
    };

    leave_trap(resumed)
}
