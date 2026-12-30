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

pub mod limits;

#[cfg(enable_vfs)]
use crate::vfs::fd_manager::FdManager;
use crate::{
    error::Error,
    mm::address_space::AddressSpace,
    scheduler::{self, wait_queue::WaitQueue},
    sync::SpinLock,
    thread::{Thread, ThreadList, ThreadNode},
};
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use core::{
    ops::DerefMut,
    sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
};
pub use limits::ProcessLimits;
use spin::Once;

#[repr(transparent)]
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pid(pub u32);

pub const ROOT_PID: Pid = Pid(1);

/// Per-process signal handler state — simplified single-buffer model for the
/// first signal in the SIGRTMIN…SIGRTMAX range that fits in 64 bits (signals
/// 1..63; signal 0 reserved as the null mask and must never be delivered).
#[derive(Copy, Clone)]
pub(crate) struct SignalAction {
    /// Handler address in user memory.
    ///
    /// `0` = `SIG_DFL` (kernel default), `usize::MAX` = `SIG_IGN`. The user
    /// side uses libc constants (`SA_DFL`, `SA_IGN`) which map into those
    /// sentinels; we only ever compare against the two bounds.
    pub sa_handler: usize,
    /// Signals to block while the handler runs.
    pub sa_mask: u64,
    /// `SA_RESTART`, `SA_RESETHAND` etc. Low bits only; we ignore the rest.
    pub sa_flags: u32,
    /// User-space `rt_sigreturn` trampoline installed as the handler's `ra`.
    pub sa_restorer: usize,
}

/// Canonical kernel sentinels for the two special user handlers.  The user
/// ABI uses `SIG_DFL = 0` / `SIG_IGN = 1` (matching Linux and the Rust `libc`
/// crate); `sigaction` normalises the user value into [`SIG_IGN_HANDLER`] at
/// the syscall boundary and translates it back on read-out.
pub(crate) const SIG_DFL_HANDLER: usize = 0;
pub(crate) const SIG_IGN_HANDLER: usize = usize::MAX;
/// User-visible `SIG_IGN` value shared with libc.
pub(crate) const USER_SIG_IGN: usize = 1;

/// Translate a user-supplied handler value into the kernel's canonical
/// representation: both `1` (`SIG_IGN`) and the legacy internal sentinel
/// `usize::MAX` become [`SIG_IGN_HANDLER`]; everything else is a real address.
#[inline]
pub(crate) fn normalize_signal_handler(handler: usize) -> usize {
    if handler == USER_SIG_IGN || handler == SIG_IGN_HANDLER {
        SIG_IGN_HANDLER
    } else {
        handler
    }
}

/// Translate a stored handler back into the user-visible `sigaction` value.
#[inline]
pub(crate) fn reported_signal_handler(handler: usize) -> usize {
    if handler == SIG_IGN_HANDLER || handler == USER_SIG_IGN {
        USER_SIG_IGN
    } else {
        handler
    }
}

// Rust gives it a non-exhaustive non-C-layout by default — `#[repr(C)]` makes
// the slot predictable so we can drop the whole table into a zero-init.
#[repr(C)]
#[derive(Copy, Clone)]
pub(crate) struct SignalState {
    /// One [`SignalAction`] per POSIX signal number. We cap at 64 slots
    /// (enough for the standard 31 regular + 31 realtime signals).
    pub sigaction: [SignalAction; 64],
    /// First 32 bytes of the queued `siginfo_t` for each pending signal
    /// (SI_QUEUE payload: si_signo/errno/code + pid/uid/sigval). Zero when the
    /// signal was queued without payload (`kill` / timer expiry); standard
    /// signals coalesce, so the first payload stays until the bit is consumed.
    pub pending_info: [[u8; 32]; 64],
    /// Signals currently masked by this thread's `sigprocmask`.
    pub sigmask: u64,
    /// Alternate signal stack (`sigaltstack`): base, size and flags
    /// (`SS_ONSTACK` = 1, `SS_DISABLE` = 2).
    pub altstack_sp: usize,
    pub altstack_size: usize,
    pub altstack_flags: i32,
    /// True while the process is executing a signal handler on the alternate
    /// stack (reported as `SS_ONSTACK` by `sigaltstack`).
    pub altstack_onstack: bool,
    /// Mask to restore when the handler injected for a `sigsuspend` returns.
    /// `deferred_restore_valid` tells whether it is armed.
    pub deferred_restore_mask: u64,
    pub deferred_restore_valid: bool,
}

/// Bit position of `signo` in a `sigset_t`; signal 1 is bit 0, as POSIX/libc
/// encode it. Signals 1..=63 fit in a `u64`.
#[inline]
pub(crate) fn signal_bit(signo: i32) -> u64 {
    1u64 << ((signo - 1) as u32)
}

impl SignalState {
    pub const fn new() -> Self {
        // Default: every signal has handler = SIG_DFL (0), no pending, no mask.
        Self {
            sigaction: [SignalAction {
                sa_handler: 0,
                sa_mask: 0,
                sa_flags: 0,
                sa_restorer: 0,
            }; 64],
            pending_info: [[0u8; 32]; 64],
            sigmask: 0,
            altstack_sp: 0,
            altstack_size: 0,
            altstack_flags: 2,
            altstack_onstack: false,
            deferred_restore_mask: 0,
            deferred_restore_valid: false,
        }
    }
}

/// Stack frame we build on the user stack to deliver a signal handler.
///
/// When a user thread takes a signal, we snapshot its current trap frame into
/// one of these, push it onto the user stack, and redirect `mepc` to the
/// handler with `a0 = signo, a1 = 0, a2 = &frame`. The handler runs on that
/// frame and when it returns (directly, or through `sigreturn`), `rt_sigreturn`
/// copies the snapshot back into the live trap frame.
///
/// The frame is `Context` followed by `signo:i32`, `saved_onstack:i32`, and
/// `saved_mask:u64`, 16-byte aligned, and is handed directly to the user side.
/// On rv64 `Context` already includes both the integer registers and the FP
/// register file (`f0`–`f31` plus `fcsr`), so snapshotting `ctx` preserves and
/// restores FP state across signal delivery without a separate FP save area.
/// The thread switch saves/restores the same FP fields while `mstatus.FS` is
/// enabled for user mode.
#[repr(C)]
pub(crate) struct SignalFrame {
    /// Saved trap-time context.  `sigreturn` restores from this.
    pub ctx: crate::arch::riscv::Context,
    /// Signal number.  Doubles as the syscall-style checksum so we can tell
    /// whether the frame was built by us or by a foreign implementation.
    pub signo: i32,
    /// Whether `altstack_onstack` was set before this handler was entered;
    /// restored by `rt_sigreturn` so `SS_ONSTACK` goes back to its old value.
    pub saved_onstack: i32,
    /// Signal mask in force before this handler was entered; restored by
    /// `rt_sigreturn`.
    pub saved_mask: u64,
}

impl SignalFrame {
    pub const SIZE: usize = core::mem::size_of::<Self>();
}

/// High bit of a zombie's exit code marking death by signal: the low 7 bits
/// are the terminating signal number. `wait4` turns it into a POSIX signal
/// status word (`WIFSIGNALED`/`WTERMSIG`) instead of `exit_code << 8`.
pub const SIGNAL_EXIT_FLAG: u32 = 0x8000_0000;

/// `Process::group_exit` when no thread has asked for a group exit.
///
/// The field is a `usize` so a `u32` exit code can never collide with the
/// sentinel on a 64-bit target.
pub const NO_GROUP_EXIT: usize = usize::MAX;

/// The status a dying thread commits to its process's zombie.
///
/// A group exit outranks everything else: once one thread asks the whole group
/// to exit, its siblings die as part of that call rather than of their own
/// accord, so the process status is the one `exit_group` named — a sibling that
/// happened to be killed while parked must not rewrite what the parent reads.
/// Without a group exit, a thread that died of a signal records the signal
/// (`WIFSIGNALED`), and only a thread that returned through `exit` records its
/// own code.
pub fn exit_status(group_code: Option<u32>, term_signal: u32, thread_code: u32) -> u32 {
    match group_code {
        Some(code) => code,
        None if term_signal != 0 => SIGNAL_EXIT_FLAG | (term_signal & 0x7f),
        None => thread_code,
    }
}

/// Whether `signo`'s default disposition (no handler installed) terminates
/// the process.
///
/// Every signal does except those POSIX defaults to ignore (SIGCHLD, SIGCONT,
/// SIGURG, SIGWINCH) and the job-control stop signals (SIGSTOP, SIGTSTP,
/// SIGTTIN, SIGTTOU): the kernel has no stop/continue support yet, so those
/// are treated as ignored rather than silently stopping nothing.
#[cfg(target_arch = "riscv64")]
fn default_action_terminates(signo: i32) -> bool {
    !matches!(signo, 17 | 18 | 19 | 20 | 21 | 22 | 23 | 28)
}

/// Try to deliver the first pending signal we can act on.
///
/// Called from the trap-return path **after** the full Context has been
/// populated.  If there is any non-masked pending signal whose handler is
/// not `SIG_DFL` (0) or `SIG_IGN` (`usize::MAX`), this modifies `ctx` in
/// place — snapshots the current state into a [`SignalFrame`] on the user
/// stack, points `mepc` at the handler, and wires up the three argument
/// registers (`a0 = signo, a1 = 0, a2 = &frame`).  Returns `true` if it did
/// inject a handler (the caller should proceed to the normal trap exit),
/// `false` if nothing needed doing (caller may fall through to the fatal arm
/// if we were invoked from there).
///
/// **Only rv64**.  `Context` is an arch-specific shape and we don't try to
/// abstract over it here.  AArch64 follows the same layout in its user syscall
/// path and can be wired up later.
#[cfg(target_arch = "riscv64")]
pub(crate) fn try_inject_signal(ctx: &mut crate::arch::riscv::Context) -> bool {
    if scheduler::current_thread_ref().state() != crate::thread::RUNNING {
        return false;
    }
    let Some(proc) = current_process() else {
        return false;
    };
    inject_signal(&proc, ctx)
}

/// Everything a returning user thread has to be told before it resumes.
///
/// Called on every trap return, so it is arranged around one process lookup
/// and two atomic reads, in this order:
///
/// * a thread that already retired has nothing to deliver to — the note below
///   says what happens if it is not checked first;
/// * a thread group that asked for `exit_group` takes this thread before any
///   signal handler does — `exit_group` is not something a program can catch,
///   and a sibling that never made the call only learns about it here: on the
///   tick for a compute loop, on the syscall return for a blocked thread;
/// * a pending mask of zero is the common case and costs one load, not the
///   signal lock.
#[cfg(target_arch = "riscv64")]
pub(crate) fn deliver_on_return(ctx: &mut crate::arch::riscv::Context) {
    // A thread that called exit() / was retired is still installed in
    // RUNNING_THREADS until the pending switch actually runs, and by then its
    // process may already have been finalized.  Asking the scheduler for the
    // current process in that window clones a handle that is on its way out,
    // which is exactly the "clone on already-dropped value" crash right after
    // "thread ... normal retired".  A dying thread has nothing to deliver to.
    if scheduler::current_thread_ref().state() != crate::thread::RUNNING {
        return;
    }
    let Some(proc) = current_process() else {
        return;
    };
    if proc.group_exit_code().is_some() {
        // A record, not a byte-at-a-time write: two harts can reach this line
        // at once (the caller and the sibling it is ending), and an
        // interleaved UART turns the status line the boot check counts into
        // two lines neither of which matches.
        crate::kprintln!(
            "[exit_group] thread 0x{:x} stopped with the group",
            crate::thread::Thread::id(scheduler::current_thread_ref())
        );
        scheduler::retire_me();
    }
    // The lock-free gate: nothing pending, nothing to do. This is the whole
    // reason `pending` lives outside `SignalState`.
    if proc.pending(Ordering::Acquire) == 0 {
        return;
    }
    inject_signal(&proc, ctx);
}

/// Inject one deliverable signal into `proc`'s trap frame, if there is one.
///
/// `proc` is passed in rather than looked up so a caller that already has the
/// handle pays one `Arc` clone for the whole return path, not one per check.
#[cfg(target_arch = "riscv64")]
fn inject_signal(proc: &Process, ctx: &mut crate::arch::riscv::Context) -> bool {
    // --- 1. Peek at signal state and pick a candidate.  Drop the lock before
    // doing anything that touches the user's stack or scheduler state. ---
    let (signo, action, mask_before, saved_mask, alt_sp, alt_size, alt_flags, saved_onstack) = {
        let mut sig = proc.signal().irqsave_lock();
        let pending = proc.pending(Ordering::Relaxed) & !sig.sigmask;
        if pending == 0 {
            return false;
        }
        let mut signo: i32 = -1;
        for candidate in 1..=63 {
            if pending & signal_bit(candidate) != 0 {
                signo = candidate;
                break;
            }
        }
        if signo < 0 {
            return false;
        }
        let bit = signal_bit(signo);
        // Consume — we're acting on it now. Released after the payload is
        // cleared so a `kill` that re-raises this number after we drop the
        // guard leaves a bit behind for the next return to user mode.
        proc.clear_pending(bit, Ordering::Release);
        sig.pending_info[signo as usize] = [0u8; 32];
        let action = sig.sigaction[signo as usize]; // Copy
        let handler = action.sa_handler;
        if handler == SIG_DFL_HANDLER && default_action_terminates(signo) {
            // Fatal default action (SIGKILL, SIGTERM, SIGSEGV, ...): the
            // process dies by this signal instead of the signal being
            // dropped. The lock guard must be released before `retire_me`.
            drop(sig);
            scheduler::current_thread_ref().set_term_signal(signo as u32);
            scheduler::retire_me();
        }
        if handler == SIG_DFL_HANDLER || handler == SIG_IGN_HANDLER || handler == USER_SIG_IGN {
            // SIG_DFL or SIG_IGN: no handler to jump to. If this delivery was
            // for a `sigsuspend`, put the caller's real mask back now.
            if sig.deferred_restore_valid {
                sig.sigmask = sig.deferred_restore_mask;
                sig.deferred_restore_valid = false;
            }
            return false;
        }
        let mask_before = sig.sigmask;
        let (saved_mask, deferred) = if sig.deferred_restore_valid {
            (sig.deferred_restore_mask, true)
        } else {
            (mask_before, false)
        };
        if deferred {
            sig.deferred_restore_valid = false;
        }
        (
            signo,
            action,
            mask_before,
            saved_mask,
            sig.altstack_sp,
            sig.altstack_size,
            sig.altstack_flags,
            i32::from(sig.altstack_onstack),
        )
    };

    // --- 2. Build SignalFrame on the user stack (alternate stack if one is
    // configured and we are not already running on it).  No locks held. ---
    let user_sp = ctx.mscratch;
    let alt_usable = alt_size != 0 && alt_flags == 0 && alt_sp != 0;
    let on_alt = alt_usable && user_sp >= alt_sp && user_sp < alt_sp.saturating_add(alt_size);
    // Once `alt_usable`, the handler runs either on the alternate stack we
    // are about to switch to or on the one we are already using.
    let new_onstack = alt_usable;
    let stack_top = if alt_usable && !on_alt {
        let top = alt_sp.saturating_add(alt_size) & !15usize;
        if top < SignalFrame::SIZE {
            return false;
        }
        top
    } else {
        user_sp
    };
    if stack_top < SignalFrame::SIZE {
        return false;
    }
    let new_sp = (stack_top - SignalFrame::SIZE) & !15usize;
    let frame_addr = new_sp;

    // The kernel runs in M-mode, which has no user translation: a store
    // through a raw user pointer faults, and the `store/AMO access fault` it
    // raises takes the kernel down instead of delivering the signal that
    // asked for it. Copy the frame through the address space, field by field
    // so no padding byte of `SignalFrame` is ever read out of kernel memory.
    let root = proc.address_space().root_address().into_raw();
    // SAFETY: `ctx` is a live `&mut Context` for the duration of this call and
    // the slice covers exactly its bytes.
    let ctx_bytes = unsafe {
        core::slice::from_raw_parts(
            (ctx as *const crate::arch::riscv::Context).cast::<u8>(),
            core::mem::size_of::<crate::arch::riscv::Context>(),
        )
    };
    let written = crate::mm::user_access::copy_to_user(
        root,
        frame_addr + core::mem::offset_of!(SignalFrame, ctx),
        ctx_bytes,
    );
    let signo_written = crate::mm::user_access::copy_to_user(
        root,
        frame_addr + core::mem::offset_of!(SignalFrame, signo),
        &signo.to_ne_bytes(),
    );
    let onstack_written = crate::mm::user_access::copy_to_user(
        root,
        frame_addr + core::mem::offset_of!(SignalFrame, saved_onstack),
        &saved_onstack.to_ne_bytes(),
    );
    let mask_written = crate::mm::user_access::copy_to_user(
        root,
        frame_addr + core::mem::offset_of!(SignalFrame, saved_mask),
        &saved_mask.to_ne_bytes(),
    );
    if written.is_err()
        || signo_written.is_err()
        || onstack_written.is_err()
        || mask_written.is_err()
    {
        // The user stack will not take the frame. Leave `ctx` alone so the
        // fault that asked for the signal remains the reported cause.
        return false;
    }

    // --- 3. Redirect the trap frame into the handler. ---
    ctx.ra = action.sa_restorer;
    ctx.a0 = signo as usize;
    ctx.a1 = 0;
    ctx.a2 = frame_addr;
    ctx.mscratch = new_sp;
    ctx.mepc = action.sa_handler;

    // --- 4. Push the signal's own bit + sa_mask onto the mask so a recursive
    // delivery blocks the handler we just set up. ---
    {
        let mut sig = proc.signal().irqsave_lock();
        sig.sigmask = mask_before | signal_bit(signo) | action.sa_mask;
        sig.altstack_onstack = new_onstack;
    }

    crate::kearly_println!(
        "inject_signal: sig={} handler=0x{:x} frame=0x{:x}",
        signo,
        action.sa_handler,
        frame_addr,
    );
    true
}

/// Restore the trap frame saved by [`try_inject_signal`] when the handler's
/// restorer issues `RtSigReturn`. Returns an errno on failure.
#[cfg(target_arch = "riscv64")]
pub(crate) fn restore_signal_frame(ctx: &mut crate::arch::riscv::Context) -> Result<(), i32> {
    let Some(proc) = current_process() else {
        return Err(libc::EPERM);
    };
    let root = proc.address_space().root_address().into_raw();
    let frame_va = ctx.mscratch;
    if frame_va == 0 || frame_va & (core::mem::align_of::<SignalFrame>() - 1) != 0 {
        return Err(libc::EINVAL);
    }
    let mut frame = core::mem::MaybeUninit::<SignalFrame>::zeroed();
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(
            frame.as_mut_ptr().cast::<u8>(),
            core::mem::size_of::<SignalFrame>(),
        )
    };
    crate::mm::user_access::copy_from_user(root, bytes, frame_va).map_err(|e| e.to_errno())?;
    // SAFETY: `copy_from_user` filled every byte of the frame; all fields are
    // plain integers.
    let frame = unsafe { frame.assume_init() };
    if !(1..=63).contains(&frame.signo) {
        return Err(libc::EINVAL);
    }
    let saved_mask = frame.saved_mask;
    let saved_onstack = frame.saved_onstack;
    let saved_ctx = frame.ctx;
    *ctx = saved_ctx;
    let mut sig = proc.signal().irqsave_lock();
    sig.sigmask = saved_mask;
    sig.altstack_onstack = saved_onstack != 0;
    Ok(())
}

/// Queue `signo` on `proc` and wake any thread blocked in `sigsuspend` /
/// `sigtimedwait` on it.
fn queue_pending_signal_with_payload(proc: &Process, signo: i32, info: Option<[u8; 32]>) {
    if !(1..=63).contains(&signo) {
        return;
    }
    {
        let mut sig = proc.signal().irqsave_lock();
        let bit = signal_bit(signo);
        if proc.pending(Ordering::Relaxed) & bit == 0 {
            sig.pending_info[signo as usize] = info.unwrap_or([0u8; 32]);
        }
        proc.raise_pending(bit, Ordering::Release);
    }
    // A thread inside this process may be parked in wait4(), which must
    // return -EINTR when a deliverable signal arrives. Wake waiters before
    // touching the atomic waker used by sigsuspend/sigtimedwait.
    proc.wake_all_waiters();
    proc.signal_waker().fetch_add(1, Ordering::Release);
    let _wake = crate::sync::atomic_wake(proc.signal_waker(), usize::MAX);
}

/// Queue `signo` without an accompanying `siginfo_t` payload.
pub(crate) fn queue_pending_signal(proc: &Process, signo: i32) {
    queue_pending_signal_with_payload(proc, signo, None);
}

/// Queue `signo` together with the first 32 bytes of a `siginfo_t` supplied by
/// `rt_sigqueueinfo`.
pub(crate) fn queue_pending_signal_with_info(proc: &Process, signo: i32, info: [u8; 32]) {
    queue_pending_signal_with_payload(proc, signo, Some(info));
}

/// `SIGCHLD` on the RISC-V / asm-generic numbering. Spelled out rather than
/// taken from `libc` because the kernel only ever needs this one number and the
/// local libc port does not define it.
const SIGCHLD: i32 = 17;

/// First 32 bytes of the `siginfo_t` Linux attaches to a `SIGCHLD`.
///
/// asm-generic LP64 layout: `si_signo`@0, `si_errno`@4, `si_code`@8, padding
/// @12, then the `SIGCHLD` arm of `_sifields` — `si_pid`@16, `si_uid`@20,
/// `si_status`@24. `si_utime`/`si_stime` would start at 32 and are the only
/// fields the kernel's 32-byte payload buffer cannot carry; a program reading
/// them back sees zeroes, which is all a signal handler can observe here
/// anyway (handlers are invoked with `a1 = 0`, i.e. "no siginfo").
///
/// `si_code` follows the exit code's provenance: a normal `exit(n)` reports
/// `CLD_EXITED` with `n`, and termination by signal reports `CLD_KILLED` with
/// the signal number — the same split `wait4` uses for the status word.
pub(crate) fn child_exit_siginfo(pid: Pid, exit_code: u32) -> [u8; 32] {
    /// Field offsets inside the prefix we hand to the signal queue.
    const OFF_SIGNO: usize = 0;
    const OFF_CODE: usize = 8;
    const OFF_PID: usize = 16;
    /// Field offsets that stay zero on purpose.
    const OFF_ERRNO: usize = 4;
    const OFF_UID: usize = 20;
    const OFF_STATUS: usize = 24;
    /// `si_code` values from the Linux `SIGCHLD` arm.
    const CLD_EXITED: u32 = 1;
    const CLD_KILLED: u32 = 2;

    let (code, status) = if exit_code & SIGNAL_EXIT_FLAG != 0 {
        (CLD_KILLED, exit_code & 0x7f)
    } else {
        (CLD_EXITED, exit_code & 0xff)
    };
    let mut info = [0u8; 32];
    let mut put = |at: usize, value: u32| info[at..at + 4].copy_from_slice(&value.to_ne_bytes());
    put(OFF_SIGNO, SIGCHLD as u32);
    put(OFF_ERRNO, 0);
    put(OFF_CODE, code);
    put(OFF_PID, pid.0);
    // No user identity is modelled, so `si_uid` stays 0 (root), as on a
    // single-user embedded boot.
    put(OFF_UID, 0);
    put(OFF_STATUS, status);
    info
}

/// Tell `parent` that its child `pid` just committed zombie.
///
/// POSIX makes `SIGCHLD`'s default disposition "ignore", and this kernel drops
/// an ignored signal when it reaches the delivery path — so for a parent that
/// has neither a handler nor the signal blocked, queuing one would only leave a
/// pending bit nobody reads, and would turn an unrelated blocking `wait4` into
/// `-EINTR`. Skipping exactly that case is not a shortcut: it is the same
/// observable behaviour with none of the side effects.
///
/// The signal is queued when the parent could actually observe it:
///
/// * a real handler is installed — it runs at the next return to user mode;
/// * `SIGCHLD` is in `sigmask` — the "block it and wait synchronously" idiom
///   (`sigtimedwait`/`sigwait`) that never installs a handler;
/// * `sigsuspend`/`sigtimedwait` users get the wake-up for free, because the
///   queue path pokes the same waker those calls sleep on.
///
/// `SIG_IGN` skips unconditionally: Linux auto-reaps in that case, this kernel
/// keeps the zombie for `wait4`, and inventing a notification the program
/// declared it does not want would only add a wake-up.
fn report_child_exit(parent: &Process, pid: Pid, exit_code: u32) {
    let (handler, blocked) = {
        let sig = parent.signal().irqsave_lock();
        (
            sig.sigaction[SIGCHLD as usize].sa_handler,
            sig.sigmask & signal_bit(SIGCHLD) != 0,
        )
    };
    if handler == SIG_IGN_HANDLER {
        return;
    }
    if handler == SIG_DFL_HANDLER && !blocked {
        return;
    }
    queue_pending_signal_with_info(parent, SIGCHLD, child_exit_siginfo(pid, exit_code));
}

/// Queue `signo` on the process with `pid`, if it exists.
pub(crate) fn queue_pending_signal_to_pid_with_info(pid: u32, signo: i32, info: [u8; 32]) -> bool {
    let Some(proc) = ProcessManager::get().process_table().get(Pid(pid)) else {
        return false;
    };
    queue_pending_signal_with_info(&proc, signo, info);
    true
}

pub fn current_process() -> Option<Arc<Process>> {
    scheduler::current_thread_ref().process()
}

/// How many processes are alive: what `sysinfo(2)` reports as `procs`.
pub fn process_count() -> usize {
    PROCESS_MANAGER.get().map_or(0, |m| m.table.count())
}

/// The process with `pid`, or `None` if no such process is alive. Used by the
/// calls that name another process (`prlimit64(2)`); self-targeted ones keep
/// using [`current_process`].
pub fn process_by_pid(pid: u32) -> Option<Arc<Process>> {
    PROCESS_MANAGER.get().and_then(|m| m.table.get(Pid(pid)))
}

/// Soft `RLIMIT_NOFILE` of the calling process, or `None` outside a process.
///
/// `open`/`dup` consult this so a lowered descriptor limit is enforced rather
/// than merely reported.
pub fn nofile_limit() -> Option<libc::rlim_t> {
    current_process().map(|p| p.limits().irqsave_read().soft(libc::RLIMIT_NOFILE))
}

pub struct ProcessTable {
    table: SpinLock<BTreeMap<Pid, Arc<Process>>>,
}

impl ProcessTable {
    pub const fn new() -> Self {
        Self {
            table: SpinLock::new(BTreeMap::new()),
        }
    }

    pub fn insert(&self, process: Arc<Process>) -> Arc<Process> {
        let mut t = self.table.irqsave_lock();
        let pid = process.pid();
        assert!(
            t.insert(pid, Arc::clone(&process)).is_none(),
            "duplicate pid {:?} in process table",
            pid,
        );
        process
    }

    pub fn get(&self, pid: Pid) -> Option<Arc<Process>> {
        self.table.irqsave_lock().get(&pid).cloned()
    }

    /// Remove a process from the table, dropping the table's strong ref.
    /// `None` if the pid was absent.
    pub fn remove(&self, pid: Pid) -> Option<Arc<Process>> {
        self.table.irqsave_lock().remove(&pid)
    }

    /// How many processes the table currently holds. This is the number
    /// `sysinfo(2)` reports as `procs`: every live process, the kernel's own
    /// root included, the way Linux counts them.
    pub fn count(&self) -> usize {
        self.table.irqsave_lock().len()
    }
}

pub struct ProcessManager {
    next_pid: AtomicU32,
    root: Arc<Process>,
    table: ProcessTable,
}

impl ProcessManager {
    fn new() -> Self {
        let root = Process::new(ROOT_PID, Weak::new()).expect("create root process failed!");
        let manager = Self {
            next_pid: AtomicU32::new(2),
            root: root.clone(),
            table: ProcessTable::new(),
        };
        manager.table.insert(root);
        manager
    }

    #[inline]
    pub fn get() -> &'static ProcessManager {
        PROCESS_MANAGER.call_once(Self::new)
    }

    pub fn root_process(&'static self) -> &'static Arc<Process> {
        &self.root
    }

    #[inline]
    pub fn process_table(&self) -> &ProcessTable {
        &self.table
    }

    pub fn create_process(&self, parent: Weak<Process>) -> Result<Arc<Process>, Error> {
        let pid = self.alloc_pid();
        let process = Process::new(pid, parent.clone())?;
        let inserted = self.table.insert(process);
        if let Some(parent_arc) = parent.upgrade() {
            parent_arc.add_child(inserted.pid(), Arc::downgrade(&inserted));
        }
        Ok(inserted)
    }

    /// Allocate a PID and register a forked child of `parent`.
    pub fn fork_process(&self, parent: &Arc<Process>) -> Result<Arc<Process>, Error> {
        let pid = self.alloc_pid();
        let process = Process::fork(pid, parent)?;
        let inserted = self.table.insert(process);
        parent.add_child(inserted.pid(), Arc::downgrade(&inserted));
        Ok(inserted)
    }

    /// Commit `Zombie` state + exit_code after a process's last thread
    /// retires. Wakes any threads blocked in `wait4`/`waitpid` in our
    /// parent process (the parent's `waiters` queue holds wait4 sleepers
    /// for all of its children).
    ///
    /// If the process is orphaned (parent Weak no longer resolves) and has
    /// no remaining threads, finalize immediately — the init reaper will do
    /// it anyway; we save a round-trip. Otherwise we keep the zombie alive
    /// so a matching waitpid can still harvest it, and drop-through to
    /// `reparent_orphans_to_root` when reaped.
    pub fn commit_zombie(&self, pid: Pid, exit_code: u32) -> Option<Arc<Process>> {
        if pid == ROOT_PID {
            return None;
        }
        let proc = self.table.get(pid)?;
        let was_alive = proc.state() == ProcessState::Alive;
        if was_alive {
            proc.become_zombie_with_code(exit_code);
            // Descriptors are closed at process termination, not at reap:
            // the zombie no longer owns any open file description.
            #[cfg(enable_vfs)]
            proc.close_files();
            if let Some(parent) = proc.parent() {
                parent.wake_all_waiters();
                // POSIX: a child's death notifies the parent. Queued after the
                // wake so a `wait4` that is about to be interrupted already
                // sees the pending bit; the zombie itself is untouched, so the
                // notification never races the reap.
                report_child_exit(&parent, pid, exit_code);
            }
        }
        if proc.has_no_threads() {
            // Reaper rule for when a Zombie can be finalized without a waitpid:
            // - Orphan: parent Weak no longer resolves → nobody will waitpid us.
            // - Root parent: the current process has no waitpid semantics in
            //   the mainline; its children must be harvested immediately.
            // - Otherwise: keep as Zombie, wake waiters, and wait for the
            //   matching wait4() to call reap_zombie().
            //
            // Resolve the parent once: `parent()` upgrades a `Weak`, so calling
            // it twice could observe two different answers if the parent dies
            // in between.
            let parent = proc.parent();
            let parent_is_root = parent.as_ref().is_some_and(|p| p.pid() == ROOT_PID);
            if parent.is_none() || parent_is_root {
                return self.finalize_destroy(&proc);
            }
        }
        None
    }

    /// Reap a zombie process: finalize_destroy (remove from table + parent
    /// children, reparent orphans, become Dead). Returns `Some(..)` only
    /// when the state was `Zombie`. `Alive`/`Dead`/absent returns `None`.
    ///
    /// Used by the `wait4` syscall when the parent decides to actually
    /// harvest the zombie. The zombie stays in the table until this point.
    pub fn reap_zombie(&self, pid: Pid) -> Option<Arc<Process>> {
        let proc = self.table.get(pid)?;
        if proc.state() != ProcessState::Zombie {
            return None;
        }
        self.finalize_destroy(&proc)
    }

    /// External, unconditional teardown request (test paths, loader aborts and
    /// the fork-failure rollback). Unlike [`Self::commit_zombie`] this does not
    /// follow the POSIX reaper rules: once the process owns no threads it
    /// leaves the table immediately, whatever its parent is. A caller that
    /// forces a teardown has no `wait4` coming back for that zombie — and no
    /// pid to wait on, in the rollback case — so keeping it would leak the
    /// table entry and the address space forever.
    ///
    /// With threads still running this only marks the process `Zombie`; the
    /// last retiring thread finalizes it through `commit_zombie`.
    pub fn destroy_process(&self, pid: Pid) -> Option<Arc<Process>> {
        if pid == ROOT_PID {
            return None;
        }
        let proc = self.table.get(pid)?;
        proc.become_zombie_with_code(0);
        if let Some(parent) = proc.parent() {
            parent.wake_all_waiters();
        }
        if proc.has_no_threads() {
            return self.finalize_destroy(&proc);
        }
        None
    }

    pub(crate) fn finalize_destroy(&self, proc: &Arc<Process>) -> Option<Arc<Process>> {
        let removed = self.table.remove(proc.pid());
        let p = removed.as_ref()?;
        // `commit_zombie` already closes descriptors at termination; this is
        // the safety net for paths that finalize without that step (forced
        // teardown, fork-failure rollback). Idempotent: the table is empty.
        #[cfg(enable_vfs)]
        p.close_files();
        if let Some(parent) = p.parent() {
            parent.remove_child(p.pid());
        }
        if p.pid() != ROOT_PID {
            reparent_orphans_to_root(&self.root, p);
        }
        p.become_dead();
        removed
    }

    pub fn alloc_pid(&self) -> Pid {
        let pid = self
            .next_pid
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |prev| {
                self.next_pid(prev)
            })
            .expect("no available pid");
        assert!(
            pid != 0 && pid != ROOT_PID.0,
            "alloc_pid invariant violated"
        );
        Pid(pid)
    }

    pub fn next_pid(&self, prev: u32) -> Option<u32> {
        let mut candidate = prev;
        loop {
            candidate = match candidate.checked_add(1) {
                None | Some(0) | Some(1) => 2,
                Some(v) => v,
            };
            if candidate == prev {
                return None;
            }
            if self.table.get(Pid(candidate)).is_none() {
                return Some(candidate);
            }
        }
    }
}

static PROCESS_MANAGER: Once<ProcessManager> = Once::new();

/// Reparent `proc`'s surviving children to `root` (the init/reaper process).
#[inline(never)]
fn reparent_orphans_to_root(root: &Arc<Process>, proc_: &Process) {
    let orphans: alloc::vec::Vec<Arc<Process>> = {
        let mut v = alloc::vec::Vec::new();
        proc_.for_each_child(|c| v.push(Arc::clone(c)));
        v
    };
    for child in orphans {
        proc_.remove_child(child.pid());
        child.set_parent(Arc::downgrade(root));
        root.add_child(child.pid(), Arc::downgrade(&child));
        // A child that already committed zombie was parked in the table
        // waiting for *this* process to `wait4` it. That reaper is gone and
        // the init process has no waitpid path, so nothing would ever
        // finalize it: reparenting alone leaks the entry (and its address
        // space) for the rest of the boot.
        if child.is_zombie() && child.has_no_threads() {
            drop(ProcessManager::get().finalize_destroy(&child));
        }
    }
}

/// Lifecycle state of a process
///
/// - `Alive`: created, may own threads, findable in the table and parent.
/// - `Zombie`: every thread has retired; the exit status is saved and the
///   entry stays in the table (and in its parent's child map) so a matching
///   `wait4` can still harvest it.
/// - `Dead`: reclamation complete; removed from the table and parent. Only
///   observable via the `Arc<Process>` returned by `destroy_process` (or held
///   by a caller) before it is dropped.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ProcessState {
    Alive,
    Zombie,
    Dead,
}

/// Parent/child topology of a process.
struct ProcessTopology {
    // Weak back-pointer to the parent process.
    parent: Weak<Process>,
    // Children of this process: Pid -> Weak<Process>.
    children: BTreeMap<Pid, Weak<Process>>,
    // Lifecycle state. Read under `irqsave_read()`,
    state: ProcessState,
    // Exit status saved on the `Alive -> Zombie` transition. `None` means the
    // process has not committed zombie yet (still Alive, or already Dead).
    exit_code: Option<u32>,
}

pub struct Process {
    pid: Pid,
    // Parent/child topology. Read with `irqsave_read()`, mutate with
    // `irqsave_write()`. Never hold two processes' topology locks at once
    // (see `ProcessManager::create_process`/`destroy_process`).
    topology: SpinLock<ProcessTopology>,
    // The threads owned by this process.
    threads: SpinLock<ThreadList>,
    // Threads of *this* process blocked in `wait4`/`waitpid` waiting for one
    // of its children to exit (or for a signal to interrupt the wait). A
    // child wakes its parent's queue when it commits zombie; queued signal
    // delivery wakes it for EINTR. The intrusive WaitEntry is detached on
    // wake-up or by `Thread::release_pending_blocker` on thread death.
    waiters: SpinLock<WaitQueue>,
    // This process's independent address space.
    address_space: Arc<AddressSpace>,
    // This process's open-file table.
    #[cfg(enable_vfs)]
    fd_manager: SpinLock<FdManager>,
    // This process's filesystem environment (the working directory today).
    // Threads of the process share it, `fork` gives the child a copy: the
    // `struct fs_struct` split, so a `cd` in one process leaves the others
    // where they were.
    #[cfg(enable_vfs)]
    fs_env: Arc<crate::vfs::fsenv::FsEnv>,
    // Resource limits (`getrlimit`/`setrlimit`). A process may only tighten
    // them, so this never changes after the kernel sets the defaults.
    limits: SpinLock<ProcessLimits>,
    // Signal handlers and pending state for this process.
    signal: SpinLock<SignalState>,
    // Signals that have been delivered but not yet acted on, one bit per
    // signal number.
    //
    // Deliberately *not* inside `signal`: every return to user mode asks
    // "is there anything to deliver?", and that question must not cost a
    // spin lock whose only other users are `kill`, `sigaction` and the timer
    // wheel. The mask is the one piece of signal state with a lock-free
    // reader on the hottest path in the kernel.
    //
    // Writers still hold `signal`, so a bit is set once and consumed once;
    // this atomic is the single copy, not a mirror of one, which is what
    // keeps the reader honest without a seqlock around it.
    pending: AtomicU64,
    // Bumped and woken whenever a signal is queued so `sigsuspend` /
    // `sigtimedwait` sleepers re-check their pending set.
    signal_waker: AtomicUsize,
    // The code `exit_group`, if one thread has asked for the whole group to
    // exit; [`NO_GROUP_EXIT`] until then. The first request wins, so the
    // siblings that die because of it keep the status its caller named.
    group_exit: AtomicUsize,
}

// SAFETY: `Process` would otherwise be `!Send` only because `threads` holds a
// `TinyArcList` (whose `AtomicListHead` is deliberately `!Send` since it stores
// a raw `NonNull`). A process never actually migrates across cores by being
// *moved* as a Rust value: once created it is pinned behind an `Arc` whose
// storage is never moved or dropped, and every field that can be touched
// concurrently (`topology`, `threads`, `fd_manager`) is already guarded by a
// `SpinLock` whose irqsave read/write guards serialize access. The remaining
// fields (`pid`, `address_space`, and `fs_env`, whose directory lives behind its
// own `SpinMutex`) are `Send + Sync`. So it is sound to move the owning
// `Arc<Process>` between threads and to share `&Process` across cores — which
// the scheduler already relies on for the root process. This unlocks
// `Once<Arc<Process>>` (the `root` field) and `Once<ProcessManager>` as
// `static` storage (both need `T: Send + Sync` for `Sync`).
unsafe impl Send for Process {}
unsafe impl Sync for Process {}

impl Process {
    pub fn new(pid: Pid, parent: Weak<Process>) -> Result<Arc<Self>, crate::error::Error> {
        let arc = Arc::new(Self {
            pid,
            topology: SpinLock::new(ProcessTopology {
                parent,
                children: BTreeMap::new(),
                state: ProcessState::Alive,
                exit_code: None,
            }),
            threads: SpinLock::new(ThreadList::new()),
            waiters: SpinLock::new(WaitQueue::new()),
            address_space: Arc::new(AddressSpace::new()?),

            #[cfg(enable_vfs)]
            fd_manager: SpinLock::new(FdManager::new()),

            #[cfg(enable_vfs)]
            fs_env: crate::vfs::fsenv::FsEnv::root(),

            limits: SpinLock::new(ProcessLimits::default()),
            signal: SpinLock::new(SignalState::new()),
            pending: AtomicU64::new(0),
            signal_waker: AtomicUsize::new(0),
            group_exit: AtomicUsize::new(NO_GROUP_EXIT),
        });
        // SAFETY: `arc` is the sole strong ref and is not yet observable by any
        // other thread, so this `&mut Process` aliases no live reference.
        let p = unsafe { Arc::as_ptr(&arc).cast_mut().as_mut().unwrap() };
        #[cfg(enable_vfs)]
        {
            p.fd_manager.irqsave_lock().init_stdio()?;
        }
        p.threads.irqsave_lock().init();
        p.waiters.irqsave_lock().init();
        Ok(arc)
    }

    pub(crate) fn fork(pid: Pid, parent: &Arc<Process>) -> Result<Arc<Self>, crate::error::Error> {
        let child_as = Arc::new(AddressSpace::new()?);
        #[cfg(paging)]
        AddressSpace::duplicate_from(&child_as, &parent.address_space)?;
        // Signal state — copy handler table and mask, but the child starts
        // with no pending signals of its own.
        let parent_sig = parent.signal.irqsave_lock();
        let mut child_sig = *parent_sig;
        child_sig.pending_info = [[0u8; 32]; 64];
        child_sig.deferred_restore_valid = false;
        child_sig.deferred_restore_mask = 0;
        drop(parent_sig);

        let arc = Arc::new(Self {
            pid,
            topology: SpinLock::new(ProcessTopology {
                parent: Arc::downgrade(parent),
                children: BTreeMap::new(),
                state: ProcessState::Alive,
                exit_code: None,
            }),
            threads: SpinLock::new(ThreadList::new()),
            waiters: SpinLock::new(WaitQueue::new()),
            address_space: child_as,
            #[cfg(enable_vfs)]
            fd_manager: SpinLock::new(parent.fd_manager.irqsave_lock().clone()),

            // The child starts in the directory it was forked in and then moves
            // on its own; the parent's later `cd` does not follow it there.
            #[cfg(enable_vfs)]
            fs_env: parent.fs_env.duplicate(),

            limits: SpinLock::new(*parent.limits.irqsave_read()),
            signal: SpinLock::new(child_sig),
            pending: AtomicU64::new(0),
            signal_waker: AtomicUsize::new(0),
            group_exit: AtomicUsize::new(NO_GROUP_EXIT),
        });
        // SAFETY: `arc` is the sole strong ref and is not yet observable.
        let p = unsafe { Arc::as_ptr(&arc).cast_mut().as_mut().unwrap() };
        p.threads.irqsave_lock().init();
        p.waiters.irqsave_lock().init();
        Ok(arc)
    }

    pub fn pid(&self) -> Pid {
        self.pid
    }

    /// This process's filesystem environment — the working directory its
    /// threads resolve relative paths against.
    #[cfg(enable_vfs)]
    pub fn fs_env(&self) -> &Arc<crate::vfs::fsenv::FsEnv> {
        &self.fs_env
    }

    pub fn parent(&self) -> Option<Arc<Process>> {
        self.topology.irqsave_read().parent.upgrade()
    }

    /// Record that `code` is the status the whole thread group is exiting with.
    ///
    /// Returns the code the group is exiting with, which is `code` unless a
    /// sibling asked first: `exit_group` in the second thread of a dying group
    /// must not rewrite the status its parent is about to read.
    pub fn request_group_exit(&self, code: u32) -> u32 {
        match self.group_exit.compare_exchange(
            NO_GROUP_EXIT,
            code as usize,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => code,
            Err(existing) => existing as u32,
        }
    }

    /// The status the group is exiting with, if any thread asked for that.
    ///
    /// Every thread that comes back to the kernel checks this before it would
    /// return to user mode, which is how a sibling that never calls
    /// `exit_group` itself still dies with the group.
    pub fn group_exit_code(&self) -> Option<u32> {
        match self.group_exit.load(Ordering::Acquire) {
            NO_GROUP_EXIT => None,
            code => Some(code as u32),
        }
    }

    /// Access this process's signal state.  Callers take the returned
    /// `SpinLockGuard` (via `irqsave_lock()`) under whatever context they
    /// already hold; the spin lock itself is IRQ-safe and cheap for short
    /// reads/writes of the `sigaction[]` table or pending mask.
    pub(crate) fn signal(&self) -> &SpinLock<SignalState> {
        &self.signal
    }

    /// The pending-and-unacted-on signal mask.
    ///
    /// This is the lock-free half of the signal state, read on every return to
    /// user mode. Writers hold [`Process::signal`] and use the load/store forms
    /// here; the value is authoritative, so a reader that sees zero knows there
    /// is nothing to deliver without taking that lock.
    #[inline]
    pub(crate) fn pending(&self, order: Ordering) -> u64 {
        self.pending.load(order)
    }

    /// Set `bits` in the pending mask. The caller holds `signal`.
    #[inline]
    pub(crate) fn raise_pending(&self, bits: u64, order: Ordering) {
        self.pending.fetch_or(bits, order);
    }

    /// Clear `bits` from the pending mask. The caller holds `signal`: the mask
    /// is atomic, but the `pending_info` payload beside it is not, and a
    /// consume that cleared a bit while another hart queued a payload would
    /// leave the two disagreeing.
    #[inline]
    pub(crate) fn clear_pending(&self, bits: u64, order: Ordering) {
        self.pending.fetch_and(!bits, order);
    }

    pub(crate) fn signal_waker(&self) -> &AtomicUsize {
        &self.signal_waker
    }

    /// Set this process's parent pointer
    pub fn set_parent(&self, parent: Weak<Process>) {
        self.topology.irqsave_write().parent = parent;
    }

    /// Current lifecycle state. See [`ProcessState`].
    pub fn state(&self) -> ProcessState {
        self.topology.irqsave_read().state
    }

    /// Exit code captured on the `Alive -> Zombie` transition. `None` for
    /// processes still alive or already dead.
    pub fn exit_code(&self) -> Option<u32> {
        self.topology.irqsave_read().exit_code
    }

    /// True once the process has committed zombie and is waiting to be
    /// reaped by a parent (or the init reaper).
    pub fn is_zombie(&self) -> bool {
        self.state() == ProcessState::Zombie
    }

    /// Transition `Alive -> Zombie` and record the exit status. Returns the
    /// *previous* state so a caller can detect a duplicate/racing destroy
    /// request (in which case the previously-written exit_code is preserved).
    pub fn become_zombie_with_code(&self, code: u32) -> ProcessState {
        let mut topo = self.topology.irqsave_write();
        let prev = topo.state;
        if prev == ProcessState::Alive {
            topo.state = ProcessState::Zombie;
            topo.exit_code = Some(code);
        }
        prev
    }

    /// Wake every thread parked in `wait4`/`waitpid` in this process.
    /// Called by a child when it commits zombie and by signal queuing so
    /// waiters re-check zombie children or return `-EINTR`.
    pub fn wake_all_waiters(&self) {
        let mut w = self.waiters.irqsave_lock();
        scheduler::wait_queue::wake_up_all(w.deref_mut());
    }

    /// Locked access to this process's wait4 waiter queue. The syscall path
    /// holds this guard across its child-state scan and `suspend_me_for`, so
    /// a child exiting or a signal arriving between scan and sleep cannot be
    /// lost: both wake paths take the same queue lock.
    pub fn wait_queue(&self) -> crate::sync::SpinLockGuard<'_, WaitQueue> {
        self.waiters.irqsave_lock()
    }

    fn become_dead(&self) {
        let mut topo = self.topology.irqsave_write();
        topo.state = ProcessState::Dead;
        // `exit_code` only has meaning while in the `Zombie` state. We
        // clear it here so any code that reaches `exit_code()` after
        // becoming dead still gets `None`, matching the Alive contract
        // (only Zombie is Some). In practice `Dead` processes are always
        // removed from the table first, so nobody calls us — but being
        // explicit keeps the API consistent.
        topo.exit_code = None;
    }

    /// Look up a child of this process by pid.
    pub fn child(&self, pid: Pid) -> Option<Arc<Process>> {
        let topo = self.topology.irqsave_read();
        topo.children.get(&pid).and_then(|w| w.upgrade())
    }

    /// Number of child processes.
    pub fn child_count(&self) -> usize {
        self.topology.irqsave_read().children.len()
    }

    pub fn has_no_children(&self) -> bool {
        self.topology.irqsave_read().children.is_empty()
    }

    /// Invoke `f` for each child process (as `Arc<Process>`).
    ///
    /// The topology read lock is held for the duration of the call, so `f`
    /// must not recursively take this process's topology write lock.
    pub fn for_each_child<F: FnMut(&Arc<Process>)>(&self, mut f: F) {
        let topo = self.topology.irqsave_read();
        for weak in topo.children.values() {
            if let Some(arc) = weak.upgrade() {
                f(&arc);
            }
        }
    }

    /// Register a child under this process's children map.
    fn add_child(&self, child_pid: Pid, child: Weak<Process>) {
        self.topology
            .irqsave_write()
            .children
            .insert(child_pid, child);
    }

    /// Remove a child entry. Returns the removed weak ref, if any.
    fn remove_child(&self, child_pid: Pid) -> Option<Weak<Process>> {
        self.topology.irqsave_write().children.remove(&child_pid)
    }

    /// This process's open-file table. Only present when VFS is enabled.
    #[cfg(enable_vfs)]
    pub fn fd_manager(&self) -> &SpinLock<FdManager> {
        &self.fd_manager
    }

    /// Close every open descriptor at process termination.
    ///
    /// POSIX requires `exit(2)` (and the last thread returning from `_start`)
    /// to close all descriptors right away, not when the parent later reaps
    /// the zombie: a device's `close` has side effects (handing the
    /// framebuffer panel back blank) and the open file descriptions must not
    /// outlive the process. Descriptors duplicated inside the process, or
    /// inherited across `fork`, share one open file description, so as in
    /// `close(2)` only the last reference runs the driver's `close`.
    #[cfg(enable_vfs)]
    pub fn close_files(&self) {
        let files = self.fd_manager.irqsave_lock().take_all();
        crate::vfs::fd_manager::close_open_files(files);
    }

    /// Access this process's resource limits.
    pub fn limits(&self) -> &SpinLock<ProcessLimits> {
        &self.limits
    }

    /// This process's independent address space.
    pub fn address_space(&self) -> &Arc<AddressSpace> {
        &self.address_space
    }

    /// The wait queue of parent threads blocked in wait4/waitpid on us.
    /// Used by the wait4 syscall path to park and resume.
    pub fn waiters(&self) -> &SpinLock<WaitQueue> {
        &self.waiters
    }

    pub fn replace_address_space(&self, new: Arc<AddressSpace>) -> Arc<AddressSpace> {
        let _irq = crate::support::DisableInterruptGuard::new();
        // SAFETY: `self` is pinned behind its owning `Arc<Process>` (storage is
        // never moved or dropped — see the `Send/Sync` impl), so casting the
        // `&self` address to `*mut Process` yields the same valid pinned place
        // and the `&mut` borrow remains well-formed. Forming it is sound only
        // while no other CPU concurrently touches `self.address_space`: the
        // irqsave guard masks interrupts on this CPU alone, so callers (e.g. the
        // `execve` path) must additionally guarantee that no sibling thread can
        // reach `address_space()` (as `scheduler::thread_as_root` does) for the
        // duration of this swap.
        let this = unsafe { (self as *const Process).cast_mut().as_mut().unwrap() };
        core::mem::replace(&mut this.address_space, new)
    }

    /// Add a thread to this process's thread list.
    ///
    /// Returns `true` when success, and `false` when failed.
    pub fn add_thread(self: &Arc<Self>, thread: ThreadNode) -> bool {
        if self.state() != ProcessState::Alive {
            return false;
        }
        let weak = Arc::downgrade(self);
        let mut list = self.threads.irqsave_lock();
        if !list.push_back(thread) {
            return false;
        }
        if let Some(t) = list.back() {
            let mut t = t.lock();
            t.set_process(weak);
        }
        true
    }

    /// Detach a thread from this process's thread list.
    ///
    /// Returns `false` if the thread is not currently linked to this process.
    pub fn remove_thread(&self, thread: &mut ThreadNode) -> bool {
        let _guard = self.threads.irqsave_lock();
        let removed = ThreadList::detach(thread);
        if removed {
            thread.lock().set_process(Weak::new());
        }
        removed
    }

    pub fn has_no_threads(&self) -> bool {
        self.threads.irqsave_lock().is_empty()
    }

    pub fn thread_count(&self) -> usize {
        self.threads.irqsave_lock().iter().count()
    }

    /// Invoke `f` for every thread owned by this process.
    ///
    /// The process's thread list lock is held for the duration of the call,
    /// so `f` must not recursively lock the same list. Thread references
    /// obtained through `f` are invalidated once `f` returns, since the lock
    /// is dropped.
    pub fn for_each_thread<F: FnMut(&Thread)>(&self, mut f: F) {
        let list = self.threads.irqsave_lock();
        for t in list.iter() {
            f(t);
        }
    }
}

impl core::fmt::Debug for Process {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let parent_pid = self.parent().map(|p| p.pid());
        let mut dbg = f.debug_struct("Process");
        dbg.field("pid", &self.pid)
            .field("parent", &parent_pid)
            .field("address_space", &self.address_space);
        #[cfg(enable_vfs)]
        dbg.field("fd_manager", &"<per-process>");
        dbg.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate as blueos;
    use alloc::{boxed::Box, sync::Arc};
    use blueos_test_macro::test;

    // Entry point for threads that the tests build via `Builder` but never
    // schedule. `Builder::build` stores the entry in the thread's context
    // (return-address + arg slots) but does *not* put it in `cleanup`, so it is
    // only ever invoked if the thread is actually run — which these threads
    // never are. Using `Entry::C` (a plain function pointer, no allocation)
    // instead of `Entry::Closure` avoids leaking a `Box::into_raw`'d closure
    // when such a thread is dropped un-run.
    extern "C" fn never_run_entry() {
        unreachable!("test-only thread must never be scheduled");
    }

    /// The `SIGCHLD` payload has to match the layout a userspace `siginfo_t`
    /// reader assumes, otherwise every field after `si_code` is shifted. Pin
    /// both `si_code` arms: normal exit, and death by signal.
    #[test]
    fn child_exit_siginfo_matches_the_asm_generic_layout() {
        fn word(info: &[u8; 32], at: usize) -> u32 {
            u32::from_ne_bytes(info[at..at + 4].try_into().unwrap())
        }

        let exit = child_exit_siginfo(Pid(42), 7);
        assert_eq!(word(&exit, 0), 17, "si_signo");
        assert_eq!(word(&exit, 4), 0, "si_errno");
        assert_eq!(word(&exit, 8), 1, "si_code = CLD_EXITED");
        assert_eq!(word(&exit, 16), 42, "si_pid");
        assert_eq!(word(&exit, 20), 0, "si_uid");
        assert_eq!(word(&exit, 24), 7, "si_status");

        let killed = child_exit_siginfo(Pid(43), SIGNAL_EXIT_FLAG | 9);
        assert_eq!(word(&killed, 8), 2, "si_code = CLD_KILLED");
        assert_eq!(word(&killed, 24), 9, "si_status = the signal number");
    }

    /// The process status a group exit names outranks what the last thread to
    /// die would otherwise have committed: a sibling killed on the way out must
    /// not rewrite what the parent reads.
    #[test]
    fn a_group_exit_outranks_the_last_thread_to_die() {
        // No group exit: the thread's own code, or the signal that killed it.
        assert_eq!(exit_status(None, 0, 7), 7);
        assert_eq!(exit_status(None, 9, 7), SIGNAL_EXIT_FLAG | 9);
        // A group exit: one status for the group, whoever retires last.
        assert_eq!(exit_status(Some(0x2a), 0, 7), 0x2a);
        assert_eq!(exit_status(Some(0x2a), 9, 7), 0x2a);
    }

    /// The first `exit_group` wins, so a second thread calling it does not
    /// change the status the parent is about to read; until then the process
    /// has no group exit at all.
    #[test]
    fn the_first_group_exit_names_the_status() {
        let process = Process::new(ROOT_PID, Weak::new()).expect("Process::new failed");
        assert_eq!(process.group_exit_code(), None);
        assert_eq!(process.request_group_exit(0x2a), 0x2a);
        assert_eq!(process.group_exit_code(), Some(0x2a));
        assert_eq!(process.request_group_exit(0x2b), 0x2a);
        assert_eq!(process.group_exit_code(), Some(0x2a));
    }

    #[test]
    fn process_basic() {
        // Root process (pid `ROOT_PID` = 1)
        let root = Process::new(ROOT_PID, Weak::new()).expect("Process::new failed");
        assert_eq!(root.pid(), ROOT_PID);
        // Root's parent is None.
        assert!(root.parent().is_none());

        // A child whose parent is root. `Pid(0)` is the auto-allocate
        // sentinel — the child gets a fresh PID (>= 2) and never collides
        // with root's `ROOT_PID`. Assert invariants rather than a fixed
        // value, since the global counter is shared across tests.
        let child = Process::new(Pid(2), Arc::downgrade(&root)).expect("Process::new failed");
        assert_ne!(child.pid(), root.pid());
        assert_eq!(child.parent().map(|p| p.pid()), Some(ROOT_PID));

        // Every process owns an empty, independent address space.
        assert!(root.address_space().is_empty());
        assert!(child.address_space().is_empty());
        assert!(!Arc::ptr_eq(root.address_space(), child.address_space()));
        #[cfg(paging)]
        assert_ne!(
            root.address_space().root_address(),
            child.address_space().root_address(),
        );

        // When VFS is enabled, every process also owns an independent
        // per-process open-file table. The syscall path resolves each
        // process's own table via `current_process()`.
        #[cfg(enable_vfs)]
        {
            // `Process::new` initializes stdio (stdin/stdout/stderr) for every
            // process, so both root and child have 3 fds and `get_file_ops(0)`
            // is `Some`.
            assert_eq!(root.fd_manager().irqsave_lock().count(), 3);
            assert!(root.fd_manager().irqsave_lock().get_file_ops(0).is_some());
            assert_eq!(child.fd_manager().irqsave_lock().count(), 3);
            assert!(child.fd_manager().irqsave_lock().get_file_ops(0).is_some());
            // Root and child do not share a fd table.
            assert!(!core::ptr::eq(
                root.fd_manager() as *const _,
                child.fd_manager() as *const _,
            ));
        }
    }

    #[test]
    fn process_dropped_parent() {
        // When the parent Arc is dropped, upgrade returns None.
        let weak = {
            let parent = Process::new(Pid(0), Weak::new()).expect("Process::new failed");
            Arc::downgrade(&parent)
        };
        let child = Process::new(Pid(0), weak).expect("Process::new failed");
        assert!(child.parent().is_none());
    }

    #[test]
    fn process_starts_with_no_threads() {
        // A freshly created process owns no threads.
        let root = Process::new(ROOT_PID, Weak::new()).expect("Process::new failed");
        assert!(root.has_no_threads());
        assert_eq!(root.thread_count(), 0);
    }

    #[test]
    fn alloc_pid_skips_reserved() {
        // alloc_pid never hands out the auto-allocate sentinel (0) or the
        // root process's reserved `ROOT_PID` (1); each returned value also
        // differs from the previous one (the counter strictly advances,
        // modulo the `u32::MAX` wrap exercised below).
        let a = ProcessManager::get().alloc_pid();
        let b = ProcessManager::get().alloc_pid();
        assert!(
            a != Pid(0) && a != ROOT_PID,
            "alloc_pid never returns 0 or ROOT_PID"
        );
        assert!(b != Pid(0) && b != ROOT_PID);
        assert!(a != b, "alloc_pid returns distinct values");
    }

    #[test]
    fn next_pid_skips_reserved_and_live() {
        let occupied = |pid: u32| {
            pid == 0
                || pid == ROOT_PID.0
                || ProcessManager::get()
                    .process_table()
                    .get(Pid(pid))
                    .is_some()
        };

        for &seed in &[0u32, 1, 2, ROOT_PID.0, u32::MAX - 1, u32::MAX] {
            let next = ProcessManager::get()
                .next_pid(seed)
                .expect("next_pid finds a free pid");
            assert!(
                !occupied(next),
                "next_pid({seed}) returned occupied pid {next}"
            );
        }

        let mut n = ROOT_PID.0;
        while occupied(n.wrapping_add(1)) {
            n = n.wrapping_add(1);
            if n == ROOT_PID.0 {
                // Table holds every allocatable pid — skip this assertion
                // rather than spin.
                break;
            }
        }
        if !occupied(n.wrapping_add(1)) {
            assert_eq!(
                ProcessManager::get().next_pid(n),
                Some(n.wrapping_add(1)),
                "next_pid stops at the first free candidate"
            );
        }
    }

    #[test]
    fn process_table_insert_get_remove() {
        let table = ProcessTable::new();

        let root = Process::new(ROOT_PID, Weak::new()).expect("Process::new failed");
        let child = Process::new(Pid(0), Arc::downgrade(&root)).expect("Process::new failed");
        let child_pid = child.pid();

        // Insert; the returned Arc is ptr-equal to the one stored.
        let stored_back = table.insert(Arc::clone(&child));
        assert!(Arc::ptr_eq(&stored_back, &child));

        // get returns a ptr-equal clone; the table retains its own ref so the
        // strong count is >= 2.
        let g = table
            .get(child_pid)
            .expect("get returned None after insert");
        assert!(Arc::ptr_eq(&g, &child));

        // get for a never-inserted pid is None.
        assert!(table.get(Pid(u32::MAX)).is_none());

        // remove drops the table's ref and returns the stored Arc (ptr-equal).
        let removed = table.remove(child_pid).expect("remove returned None");
        assert!(Arc::ptr_eq(&removed, &child));

        // After removal the pid is gone: both get and a second remove are None.
        assert!(table.get(child_pid).is_none());
        assert!(table.remove(child_pid).is_none());

        // Sanity: root is unaffected by being a weak parent here.
        assert_eq!(child.parent().map(|p| p.pid()), Some(ROOT_PID));
    }

    /// A `fork`ed child inherits the directory it was forked in, and from then
    /// on the two processes move independently.
    ///
    /// This is what the `fs_env` field exists for: with one kernel-wide working
    /// directory, either one `cd` moved the other process or the child could not
    /// have its own at all.
    #[test]
    fn a_forked_child_gets_its_own_working_directory() {
        let dir = c"/fsenv-fork";
        assert_eq!(crate::vfs::syscalls::mkdir(dir.as_ptr(), 0o755), 0);

        let parent = Process::new(ROOT_PID, Weak::new()).expect("Process::new failed");
        let sub = crate::vfs::path::lookup_path("/fsenv-fork").expect("the test directory");
        parent.fs_env().set_cwd(sub);

        let child = Process::fork(Pid(0), &parent).expect("Process::fork failed");
        assert_eq!(child.fs_env().cwd().get_full_path(), "/fsenv-fork");

        let root = crate::vfs::path::lookup_path("/").expect("the root");
        child.fs_env().set_cwd(root);
        assert_eq!(child.fs_env().cwd().get_full_path(), "/");
        // The parent is where it was: the child's move is its own.
        assert_eq!(parent.fs_env().cwd().get_full_path(), "/fsenv-fork");

        assert_eq!(crate::vfs::syscalls::rmdir(dir.as_ptr()), 0);
    }

    #[test]
    fn process_children_registered_on_create() {
        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();
        assert!(root.has_no_children());
        assert_eq!(root.child_count(), 0);

        let child = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process failed");
        let child_pid = child.pid();

        // The child is now visible under root's children map.
        assert_eq!(root.child_count(), 1);
        assert!(Arc::ptr_eq(
            &root.child(child_pid).expect("child lookup failed"),
            &child,
        ));
        // Unknown pid returns None.
        assert!(root.child(Pid(u32::MAX)).is_none());

        // Clean up so the global root is not polluted for later tests that
        // assert `root.has_no_children()` at entry.
        mgr.destroy_process(child_pid);
        assert!(root.has_no_children());
    }

    #[test]
    fn process_children_removed_on_destroy() {
        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();

        let child = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process failed");
        let child_pid = child.pid();
        assert_eq!(root.child_count(), 1);

        mgr.destroy_process(child_pid);
        assert!(root.child(child_pid).is_none());
        assert_eq!(root.child_count(), 0);
        assert!(root.has_no_children());
    }

    #[test]
    fn process_children_reparented_on_destroy() {
        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();
        assert!(root.has_no_children());

        // mid is a child of root; grand is a child of mid.
        let mid = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process failed");
        let grand = mgr
            .create_process(Arc::downgrade(&mid))
            .expect("create_process failed");
        let grand_pid = grand.pid();
        assert_eq!(mid.child_count(), 1);
        assert_eq!(root.child_count(), 1); // mid

        drop(grand); // drop our strong ref; the table still holds grand
        mgr.destroy_process(mid.pid());

        // grand is still in the table, and its parent is now root.
        let grand_proc = mgr
            .process_table()
            .get(grand_pid)
            .expect("grandchild survived in table");
        assert!(Arc::ptr_eq(
            &grand_proc.parent().expect("grand has a parent"),
            &root
        ));
        // mid is gone from root's children; grand took its place.
        assert!(root.child(mid.pid()).is_none());
        assert!(root.child(grand_pid).is_some());
        assert_eq!(root.child_count(), 1);

        // Cleanup: leave root with no children for later tests.
        mgr.destroy_process(grand_pid);
        assert!(root.has_no_children());
    }

    #[test]
    fn process_root_has_no_parent() {
        let root = ProcessManager::get().root_process().clone();
        assert!(root.parent().is_none());
    }

    #[test]
    fn process_child_parent_roundtrip() {
        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();
        let child = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process failed");
        let parent = child.parent().expect("child has no parent");
        assert!(Arc::ptr_eq(&parent, &root));
        // Clean up so the global root is not polluted for later tests.
        mgr.destroy_process(child.pid());
        assert!(root.has_no_children());
    }

    #[test]
    fn process_for_each_child() {
        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();

        let c1 = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process failed");
        let c2 = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process failed");

        let mut visited: alloc::vec::Vec<Pid> = alloc::vec::Vec::new();
        root.for_each_child(|c| visited.push(c.pid()));
        visited.sort();

        let mut expected = alloc::vec![c1.pid(), c2.pid()];
        expected.sort();
        assert_eq!(visited, expected);

        // Clean up so the global root is not polluted for later tests that
        // assert `root.has_no_children()` at entry.
        mgr.destroy_process(c1.pid());
        mgr.destroy_process(c2.pid());
        assert!(root.has_no_children());
    }

    // Multi-threaded concurrency on root's parent/child topology
    #[test(thread = 3, repeat = 2)]
    fn process_concurrent_topology_mutation() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        // Role allocator: 0 = adder, 1 = remover, 2 = reader.
        static ROLE: AtomicUsize = AtomicUsize::new(0);
        const ROLE_ADDER: usize = 0;
        const ROLE_REMOVER: usize = 1;
        const ROLE_READER: usize = 2;
        const ITERS: usize = 20;

        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();
        let role = ROLE.fetch_add(1, Ordering::Relaxed) % 3;

        match role {
            ROLE_ADDER => {
                // Create child processes under root
                let mut created: alloc::vec::Vec<Pid> = alloc::vec::Vec::new();
                for _ in 0..ITERS {
                    let child = mgr
                        .create_process(Arc::downgrade(&root))
                        .expect("create_process failed in adder");
                    created.push(child.pid());
                    crate::scheduler::yield_me();
                }
                // Cleanup: remove every pid we created
                for pid in created {
                    let _ = mgr.destroy_process(pid);
                }
            }
            ROLE_REMOVER => {
                // Destroy child processes that the adder created
                for _ in 0..ITERS {
                    // Collect at most one target pid under the read lock.
                    let target: Option<Pid> = {
                        let mut found: Option<Pid> = None;
                        root.for_each_child(|c| {
                            if found.is_none() {
                                found = Some(c.pid());
                            }
                        });
                        found
                    };
                    if let Some(pid) = target {
                        let _ = mgr.destroy_process(pid);
                    }
                    crate::scheduler::yield_me();
                }
            }
            _ => {
                // Reader: iterate `for_each_child` while adder/remover mutate
                // the same root's children map.
                let mut read_iters = 0usize;
                for _ in 0..ITERS {
                    let mut seen: alloc::vec::Vec<Pid> = alloc::vec::Vec::new();
                    root.for_each_child(|c| {
                        let parent = c.parent();
                        assert!(
                            parent.is_some(),
                            "for_each_child observed a child with no parent"
                        );
                        assert!(
                            Arc::ptr_eq(parent.as_ref().unwrap(), &root),
                            "for_each_child observed a child whose parent is not root"
                        );
                        seen.push(c.pid());
                    });
                    let mut sorted = seen.clone();
                    sorted.sort_unstable();
                    sorted.dedup();
                    assert_eq!(
                        seen.len(),
                        sorted.len(),
                        "for_each_child observed duplicate pids in one snapshot"
                    );
                    read_iters += 1;
                    crate::scheduler::yield_me();
                }
                assert!(read_iters > 0, "reader never iterated for_each_child");
            }
        }
    }

    // Exercise the `Alive -> Zombie -> Dead` lifecycle when `destroy_process`
    // is called while a process still owns a surviving thread.
    #[test]
    fn process_state_zombie_then_dead_on_last_thread() {
        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();
        assert!(root.has_no_children());

        let child = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process failed");
        let child_pid = child.pid();
        assert_eq!(child.state(), ProcessState::Alive);
        assert!(child.has_no_threads());

        // The worker waits on a 2-party barrier before retiring. This lets the
        // main thread request destroy before the worker retires, so the retire
        // path sees a `Zombie` process (not `Alive`) and routes through
        // `destroy_process`. `Builder::build` creates the worker without
        // enqueuing it for running, so `set_process` completes (in `add_thread`
        // below) before the worker can be scheduled — closing the race where
        // the worker retired with a dangling `process` `Weak`. Start it only
        // after linking.
        let release = Arc::new(crate::sync::ConstBarrier::<{ 2 }>::new());
        let release_w = release.clone();
        let worker =
            crate::thread::Builder::new(crate::thread::Entry::Closure(Box::new(move || {
                release_w.wait();
                crate::scheduler::retire_me();
            })))
            .build();

        // Link the worker to the child so the retire path can reach the child
        // through `old.process()`.
        assert!(child.add_thread(worker.clone()));
        let _ok = crate::scheduler::queue_ready_thread(crate::thread::IDLE, worker);
        assert_eq!(_ok, Ok(()));
        assert!(!child.has_no_threads());
        assert_eq!(child.state(), ProcessState::Alive);

        // Destroy requested while a thread survives: become `Zombie`, return
        // `None`. The child stays in the table and under root so the worker's
        // `Weak<Process>` keeps resolving.
        assert!(mgr.destroy_process(child_pid).is_none());
        assert_eq!(child.state(), ProcessState::Zombie);
        assert!(mgr.process_table().get(child_pid).is_some());
        assert!(root.child(child_pid).is_some());

        // A duplicate/racing destroy request is a no-op: still `Zombie`.
        assert!(mgr.destroy_process(child_pid).is_none());
        assert_eq!(child.state(), ProcessState::Zombie);

        // Release the worker. It retires; the retire path removes it from the
        // child's thread list, sees `has_no_threads()`, and calls
        // `destroy_process` — whose `Zombie` arm finalizes, completing the
        // deferred reclamation.
        release.wait();

        // Poll until the child reaches `Dead`. `become_dead()` is the last step
        // of `finalize_destroy`, so once state is `Dead` the pid has already
        // been removed from the table and from root's children. The retire path
        // runs asynchronously once the worker is dispatched to exit, so yield
        // between checks. The bound turns a hang into a loud failure. (Polling
        // `child()` or `process_table()` instead would race the ordering
        // between `remove_child`/`table.remove` and `become_dead`.)
        while child.state() != ProcessState::Dead {
            crate::scheduler::yield_me();
        }
        // Reaped: pid gone from the table, no longer a child of root, and the
        // process (still held alive by our local `child` Arc) is `Dead`.
        assert!(mgr.process_table().get(child_pid).is_none());
        assert!(root.child(child_pid).is_none());
        assert!(root.has_no_children());
    }

    #[test]
    fn process_state_destroy_races_last_thread_retire() {
        const ITERS: usize = 64;
        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();

        for _ in 0..ITERS {
            let child = mgr
                .create_process(Arc::downgrade(&root))
                .expect("create_process failed");
            let child_pid = child.pid();
            assert_eq!(child.state(), ProcessState::Alive);

            // `Builder::build` creates the worker but does NOT enqueue it for
            // running (unlike `spawn`/`start`, which call `queue_ready_thread`
            // before returning). This closes the race where the worker could be
            // scheduled and retire before `add_thread`→`set_process` completes:
            // that left worker's `process` a dangling `Weak`, so the retire
            // path never reached `destroy_process` and the child stayed Zombie
            // forever (the original timeout root cause). Link first, then start.
            // No barrier: once started, the worker's retire races the main
            // thread's `destroy_process` below. Both interleavings converge on
            // Dead — this is the unique invariant test 2 verifies, distinct
            // from `process_state_zombie_then_dead_on_last_thread` which uses a
            // barrier to force the destroy-first ordering.
            let worker =
                crate::thread::Builder::new(crate::thread::Entry::Closure(Box::new(|| {
                    crate::scheduler::retire_me()
                })))
                .build();
            assert!(child.add_thread(worker.clone()));
            let _ok = crate::scheduler::queue_ready_thread(crate::thread::IDLE, worker);
            assert_eq!(_ok, Ok(()));

            // Race: the main thread requests destroy while the worker may
            // already be retiring (or retired) on another CPU. Regardless of
            // interleaving, the child must end up reaped: `destroy_process`
            // commits `Zombie` first, so exactly one of {destroy fast-path,
            // retire-path finalize} reclaims it.
            let _ = mgr.destroy_process(child_pid);

            // Poll until Dead: `become_dead` is the final step of
            // `finalize_destroy`, so Dead implies the pid is already gone from
            // the table and root's children.
            while child.state() != ProcessState::Dead {
                crate::scheduler::yield_me();
            }
            assert!(mgr.process_table().get(child_pid).is_none());
            assert!(root.child(child_pid).is_none());
        }
        assert!(root.has_no_children());
    }

    #[test]
    fn process_root_is_immortal() {
        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();
        assert_eq!(root.pid(), ROOT_PID);
        assert_eq!(root.state(), ProcessState::Alive);

        // A direct destroy request on root is a no-op: state stays Alive, root
        // stays in the table, root_process() keeps resolving to the same Arc.
        assert!(mgr.destroy_process(ROOT_PID).is_none());
        assert_eq!(root.state(), ProcessState::Alive);
        assert!(mgr.process_table().get(ROOT_PID).is_some());
        assert!(Arc::ptr_eq(mgr.root_process(), &root));

        // A duplicate/racing destroy is still a no-op.
        assert!(mgr.destroy_process(ROOT_PID).is_none());
        assert_eq!(root.state(), ProcessState::Alive);
        assert!(Arc::ptr_eq(mgr.root_process(), &root));

        // The proof of immortality: root is still fully functional after the
        // (would-be) destroy. A child created under root resolves and reaps
        // cleanly, leaving root's topology pristine. If the guard had regressed
        // (root became Zombie/Dead), `create_process` under root would either
        // fail or leave the child's parent `Weak` dangling.
        let after = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process after root-destroy failed");
        assert_eq!(after.state(), ProcessState::Alive);
        assert_eq!(after.parent().map(|p| p.pid()), Some(ROOT_PID));
        // Threadless child: destroy finalizes straight through to Dead.
        assert!(mgr.destroy_process(after.pid()).is_some());
        assert_eq!(after.state(), ProcessState::Dead);
        assert!(mgr.process_table().get(after.pid()).is_none());
        assert!(root.child(after.pid()).is_none());
        assert!(root.has_no_children());
    }

    #[test]
    fn process_destroy_absent_and_dead_returns_none() {
        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();
        assert!(root.has_no_children());

        // A pid that was never allocated. Pick one well clear of the live range
        // (the global counter is shared across tests, so assert absence rather
        // than a fixed value). `Pid(u32::MAX)` is reserved/never handed out by
        // `alloc_pid` (it short-circuits to `None` long before this).
        let absent = Pid(u32::MAX - 1);
        assert!(mgr.process_table().get(absent).is_none());
        assert!(mgr.destroy_process(absent).is_none());
        // No side effects: table and root topology unchanged.
        assert!(mgr.process_table().get(absent).is_none());
        assert!(root.has_no_children());

        // A process that is already `Dead`. Build one by destroying a
        // threadless child (Alive + no threads => `destroy_process` finalizes
        // straight through to Dead).
        let child = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process failed");
        let child_pid = child.pid();
        assert_eq!(child.state(), ProcessState::Alive);
        assert!(child.has_no_threads());

        assert!(mgr.destroy_process(child_pid).is_some());
        assert_eq!(child.state(), ProcessState::Dead);
        assert!(mgr.process_table().get(child_pid).is_none());
        assert!(root.child(child_pid).is_none());

        // Now Dead: a second destroy is a no-op returning None. The process is
        // no longer in the table (so `table.get` already returns None), but if
        // it were still present this would still hit the `Dead => None` arm.
        assert!(mgr.destroy_process(child_pid).is_none());
        assert!(root.has_no_children());
    }

    #[test]
    fn process_add_thread_rejects_non_alive() {
        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();
        assert!(root.has_no_children());

        // --- Zombie case -------------------------------------------------
        // To reach `Zombie` (not Dead) we need a surviving thread: destroy a
        // process that still owns a barrier-gated worker. The `Alive` arm of
        // `destroy_process` commits `Zombie` and, seeing threads remain,
        // returns `None` without finalizing.
        let zombie_child = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process failed");
        let zombie_pid = zombie_child.pid();

        let release = Arc::new(crate::sync::ConstBarrier::<{ 2 }>::new());
        let release_w = release.clone();
        let keeper = crate::thread::spawn(move || {
            release_w.wait();
            crate::scheduler::retire_me();
        })
        .expect("spawn keeper failed");
        assert!(zombie_child.add_thread(keeper));
        assert!(mgr.destroy_process(zombie_pid).is_none());
        assert_eq!(zombie_child.state(), ProcessState::Zombie);

        // A thread built but not yet linked. `add_thread` to a `Zombie`
        // process must return `false` and must leave the thread's `process`
        // `Weak` empty (never set by `set_process`).
        let mut reject =
            crate::thread::Builder::new(crate::thread::Entry::C(never_run_entry)).build();
        assert!(!zombie_child.add_thread(reject.clone()));
        assert!(reject.process().is_none());

        // Detach the rejected thread from the global queue so it doesn't leak;
        // the Arc then drops to zero and the Thread is reclaimed. `Drop for
        // Thread` debug-asserts both `sched_node` and `process_node` are
        // detached — satisfied here (sched via this remove, process_node was
        // never linked since `add_thread` returned false).
        assert!(crate::thread::GlobalQueueVisitor::remove(&mut reject));

        // Release the keeper so the Zombie child finalizes and reaps.
        release.wait();
        let mut spins = 0u32;
        while zombie_child.state() != ProcessState::Dead {
            crate::scheduler::yield_me();
            spins += 1;
            assert!(spins < 100_000, "zombie child never reaped");
        }
        assert!(root.child(zombie_pid).is_none());

        // --- Dead case ---------------------------------------------------
        // A Dead process is even lower-leverage: `add_thread` must reject it
        // too. Build a Dead child (threadless destroy finalizes to Dead).
        let dead_child = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process failed");
        let dead_pid = dead_child.pid();
        assert!(mgr.destroy_process(dead_pid).is_some());
        assert_eq!(dead_child.state(), ProcessState::Dead);

        let mut reject2 =
            crate::thread::Builder::new(crate::thread::Entry::C(never_run_entry)).build();
        assert!(!dead_child.add_thread(reject2.clone()));
        assert!(reject2.process().is_none());
        assert!(crate::thread::GlobalQueueVisitor::remove(&mut reject2));

        assert!(root.has_no_children());
    }

    #[test]
    fn process_remove_thread_semantics() {
        let mgr = ProcessManager::get();
        let root = mgr.root_process().clone();
        assert!(root.has_no_children());

        let child = mgr
            .create_process(Arc::downgrade(&root))
            .expect("create_process failed");
        let child_pid = child.pid();

        // --- False path: thread not linked to this process ----------------
        // Build a thread but never `add_thread` it. Its `process_node` is not
        // linked to any process list, so `ThreadList::detach` returns `false`
        // and `remove_thread` propagates that without touching `set_process`.
        let mut unlinked =
            crate::thread::Builder::new(crate::thread::Entry::C(never_run_entry)).build();
        assert!(unlinked.process().is_none());
        assert!(!child.remove_thread(&mut unlinked));
        // Still no owner, and the child's thread list is still empty.
        assert!(unlinked.process().is_none());
        assert!(child.has_no_threads());
        // Detach from the global queue so the unlinked thread doesn't leak.
        assert!(crate::thread::GlobalQueueVisitor::remove(&mut unlinked));

        // --- Success path: linked then removed ----------------------------
        // A barrier-gated worker so we control when it retires. `add_thread`
        // links it and sets `process` to the child's `Weak`; `remove_thread`
        // detaches and clears the `Weak` back to empty.
        let release = Arc::new(crate::sync::ConstBarrier::<{ 2 }>::new());
        let release_w = release.clone();
        let worker = crate::thread::spawn(move || {
            release_w.wait();
            crate::scheduler::retire_me();
        })
        .expect("spawn worker failed");
        assert!(child.add_thread(worker.clone()));
        assert!(!child.has_no_threads());
        assert_eq!(worker.process().map(|p| p.pid()), Some(child_pid));

        // Remove the worker from the child's list *before* it retires. After a
        // successful remove, the worker's `process()` is `None` again.
        let mut worker_mut = worker.clone();
        assert!(child.remove_thread(&mut worker_mut));
        assert!(worker.process().is_none());
        assert!(child.has_no_threads());

        // Reap the child ourselves. We just cleared the worker's `process`
        // `Weak`, so when the worker retires its retire path will see
        // `old.process() == None` and *not* call `destroy_process` for the
        // child — left to its own, the child would leak as a threadless
        // `Alive` process. Destroying it now (threadless => straight to Dead)
        // reclaims it deterministically. The worker, still scheduled, later
        // retires harmlessly: its `process()` is `None`, so it touches no
        // process; `take_cleanup` (None for a `spawn` closure) reaps it.
        assert!(mgr.destroy_process(child_pid).is_some());
        assert_eq!(child.state(), ProcessState::Dead);
        assert!(root.child(child_pid).is_none());

        // Release the barrier so the detached worker actually runs and
        // retires. The worker's `process()` is `None`, so its retire path
        // touches no process; it just transitions to `RETIRED` and the
        // scheduler reaps the worker Arc itself once it switches out. Poll for
        // the `RETIRED` state so a hang (e.g. worker never scheduled) becomes a
        // loud failure rather than a silent leak into the next test.
        release.wait();
        let mut spins = 0u32;
        while worker.state() != crate::thread::RETIRED {
            crate::scheduler::yield_me();
            spins += 1;
            assert!(spins < 100_000, "detached worker never retired");
        }
        assert!(root.has_no_children());
    }
}
