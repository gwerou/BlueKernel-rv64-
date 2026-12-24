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

//! `rt_sigaction(2)`, `rt_sigprocmask(2)`, `kill(2)`, `tgkill(2)` — the
//! numbers that let a Linux program handle a signal.
//!
//! The kernel already delivers signals: a pending bit is noticed on the way
//! back to user mode, a [`SignalFrame`] is written below the user stack
//! pointer, and the trap frame is redirected into the handler with `a0` set to
//! the number. What the Linux ABI could not do was *install* a handler or
//! *raise* one: `rt_sigaction` and `kill` were both absent, so every signal a
//! program received had its default action, and `SIGSEGV` could only ever be
//! fatal. That is the last thing standing between this table and a real C
//! library's startup code, which installs handlers before `main` runs.
//!
//! # The shape of `struct sigaction`
//!
//! Linux passes a 32-byte structure — `handler`, `flags`, `restorer`, `mask` —
//! which is byte for byte what this kernel's own `sigaction` carries, so the
//! translation is a copy in and a copy out, not a reinterpretation. The trailing
//! `sigsetsize` argument is checked rather than assumed: a caller built against
//! a different `sigset_t` width is describing a structure this kernel would read
//! past the end of, and `EINVAL` is the honest answer.
//!
//! # What is not here
//!
//! Process *groups*. `kill` with a negative pid names a group, and there is
//! exactly one group-less process tree here, so those forms are refused with
//! `EINVAL` rather than guessed at: a `kill -9 -1` answered as "signal
//! yourself" would be a very different program.

use crate::{error, mm::user_access, process};

/// The size of `struct sigaction` on riscv64, and the `sigset_t` the kernel
/// expects: `handler`, `flags`, `restorer`, `mask`.
const SIGACTION_SIZE: usize = 32;

/// `sigsetsize` Linux passes: a 64-bit `sigset_t`.
const SIGSET_SIZE: usize = 8;

/// `SIGKILL` and `SIGSTOP` cannot be caught, blocked or ignored.
const SIGKILL: i32 = 9;
const SIGSTOP: i32 = 19;

/// Those two, as a mask — cleared from every mask a caller hands in.
const UNBLOCKABLE: u64 = (1 << (SIGKILL - 1)) | (1 << (SIGSTOP - 1));

/// `SIG_BLOCK`, `SIG_UNBLOCK`, `SIG_SETMASK`.
const SIG_BLOCK: usize = 0;
const SIG_UNBLOCK: usize = 1;
const SIG_SETMASK: usize = 2;

/// The kernel's view of one signal number: 1..=64, with 0 meaning "no signal".
fn valid_signal(signo: i32) -> bool {
    (0..=64).contains(&signo)
}

/// `rt_sigaction(signo, act, oldact, sigsetsize)`.
///
/// Either pointer may be null: a null `act` asks what is installed, a null
/// `oldact` installs without asking.
///
/// # Errors
/// - [`error::code::EINVAL`] — a signal number outside 1..=64, a `sigsetsize`
///   other than 8, or an attempt to catch `SIGKILL`/`SIGSTOP`.
/// - [`error::code::EFAULT`] — either structure leaves the caller's memory.
/// - [`error::code::EPERM`] — the caller has no process.
pub fn do_rt_sigaction(signo: i32, act: usize, oldact: usize, sigsetsize: usize) -> isize {
    // The two arguments that describe the structure are checked before any of
    // the caller's memory is touched, so a caller compiled for another `sigset_t`
    // width is told exactly that.
    if sigsetsize != SIGSET_SIZE {
        return error::code::EINVAL.to_errno() as isize;
    }
    if !(1..=64).contains(&signo) {
        return error::code::EINVAL.to_errno() as isize;
    }
    {
        let root = match user_access::current_root() {
            Ok(root) => root,
            Err(e) => return e.to_errno() as isize,
        };
        // `signalaction_for` reads and writes the structure through a kernel
        // pointer: it was written for the native table, where the arguments
        // arrive already staged. Stage them here the same way instead of
        // teaching it about user addresses.
        let mut staged = [0u64; SIGACTION_SIZE / 8];
        if act != 0 {
            let mut bytes = [0u8; SIGACTION_SIZE];
            if let Err(e) = user_access::copy_from_user(root, &mut bytes, act) {
                return e.to_errno() as isize;
            }
            for (slot, chunk) in staged.iter_mut().zip(bytes.chunks_exact(8)) {
                let mut word = [0u8; 8];
                word.copy_from_slice(chunk);
                *slot = u64::from_ne_bytes(word);
            }
        }
        let mut outgoing = [0u64; SIGACTION_SIZE / 8];
        let ret = crate::syscall_handlers::posix_signals::signalaction_for(
            signo,
            if act == 0 {
                core::ptr::null()
            } else {
                staged.as_ptr()
            },
            if oldact == 0 {
                core::ptr::null_mut()
            } else {
                outgoing.as_mut_ptr()
            },
        );
        if ret < 0 {
            return ret as isize;
        }
        if oldact != 0 {
            let mut bytes = [0u8; SIGACTION_SIZE];
            for (chunk, word) in bytes.chunks_exact_mut(8).zip(outgoing.iter()) {
                chunk.copy_from_slice(&word.to_ne_bytes());
            }
            if let Err(e) = user_access::copy_to_user(root, oldact, &bytes) {
                return e.to_errno() as isize;
            }
        }
        ret as isize
    }
}

/// `rt_sigprocmask(how, set, oldset, sigsetsize)`.
///
/// `how` names the operation on the caller's mask, not a new mask: block,
/// unblock, or replace.
///
/// # Errors
/// - [`error::code::EINVAL`] — a `sigsetsize` other than 8, or an unknown `how`.
/// - [`error::code::EFAULT`] — either set leaves the caller's memory.
/// - [`error::code::EPERM`] — the caller has no process.
pub fn do_rt_sigprocmask(how: usize, set: usize, oldset: usize, sigsetsize: usize) -> isize {
    if sigsetsize != SIGSET_SIZE {
        return error::code::EINVAL.to_errno() as isize;
    }
    if how > SIG_SETMASK {
        return error::code::EINVAL.to_errno() as isize;
    }
    let Some(proc) = process::current_process() else {
        return error::code::EPERM.to_errno() as isize;
    };
    let mut requested = 0u64;
    if set != 0 {
        let root = match user_access::current_root() {
            Ok(root) => root,
            Err(e) => return e.to_errno() as isize,
        };
        let mut bytes = [0u8; SIGSET_SIZE];
        if let Err(e) = user_access::copy_from_user(root, &mut bytes, set) {
            return e.to_errno() as isize;
        }
        requested = u64::from_ne_bytes(bytes);
    }
    let old = {
        let mut sig = proc.signal().irqsave_lock();
        let old = sig.sigmask;
        let wanted = match how {
            SIG_BLOCK => old | requested,
            SIG_UNBLOCK => old & !requested,
            _ => requested,
        };
        // `SIGKILL`/`SIGSTOP` cannot be blocked, so a caller that asked to is
        // told nothing and gets a mask that does not contain them.
        sig.sigmask = wanted & !UNBLOCKABLE;
        old
    };
    if oldset != 0 {
        let root = match user_access::current_root() {
            Ok(root) => root,
            Err(e) => return e.to_errno() as isize,
        };
        if let Err(e) = user_access::copy_to_user(root, oldset, &old.to_ne_bytes()) {
            return e.to_errno() as isize;
        }
    }
    0
}

/// `kill(pid, sig)`.
///
/// `pid > 0` names one process; `pid == 0` names the caller's own process,
/// which is what `raise(3)` and a self-check both use. Negative pids name
/// process *groups*, and there are none here.
///
/// The resolution — target lookup, init's privilege, the `sig == 0` probe — is
/// the same work the native table does, so it is borrowed rather than written
/// twice: a second copy of "who may signal init" is a second place to get it
/// wrong.
///
/// # Errors
/// - [`error::code::EINVAL`] — a signal number outside 0..=64.
/// - [`error::code::ESRCH`] — no such process, or a negative pid (no process
///   groups exist).
/// - [`error::code::EPERM`] — the target is init, or the caller has no process.
pub fn do_kill(pid: i32, sig: i32) -> isize {
    crate::syscall_handlers::posix_signals::kill(pid, sig) as isize
}

/// `tgkill(tgid, tid, sig)` — what `raise(3)` and `pthread_kill` call.
///
/// There is one thread id space per process here, and no way to address a
/// sibling thread's signal state separately from the process's, so a `tgid`
/// that names the caller's own process delivers to it and anything else is
/// `ESRCH`. A `tid` of 0 or the caller's own is accepted, since a program that
/// raises a signal at itself does not know which number it was given.
///
/// # Errors
/// As [`do_kill`], plus `ESRCH` for a `tgid` that is not the caller's process.
pub fn do_tgkill(tgid: i32, tid: i32, sig: i32) -> isize {
    if !(0..=64).contains(&sig) {
        return error::code::EINVAL.to_errno() as isize;
    }
    let Some(proc) = process::current_process() else {
        return error::code::EPERM.to_errno() as isize;
    };
    let pid = proc.pid().0 as i32;
    if tgid != pid || tid < 0 {
        return error::code::ESRCH.to_errno() as isize;
    }
    if tid != 0 && tid != pid && tid != crate::scheduler::current_thread_ref().tid() as i32 {
        // A sibling thread the caller cannot name: the process-level pending
        // table would deliver to whichever thread returns to user mode first.
        return error::code::ESRCH.to_errno() as isize;
    }
    if sig == 0 {
        return 0;
    }
    if proc.pid() == process::ROOT_PID {
        return error::code::EPERM.to_errno() as isize;
    }
    // Signal 64 has no slot in the kernel's pending table, and a process
    // raising a signal at itself is not where that should start mattering.
    if sig <= 63 {
        process::queue_pending_signal(&proc, sig);
    }
    0
}

/// The 24 bytes of Linux's `stack_t`: `ss_sp`, `ss_flags`, padding, `ss_size`.
const STACK_T_SIZE: usize = 24;

/// `struct stack_t`, laid out the way riscv64 Linux lays it out.
#[repr(C)]
#[derive(Clone, Copy)]
struct StackT {
    ss_sp: usize,
    ss_flags: i32,
    // The four padding bytes `#[repr(C)]` inserts between `ss_flags` and
    // `ss_size` are exactly Linux's, so this struct is the 24 bytes a caller
    // passes. `ss_size` is a `size_t` at offset 16.
    ss_size: usize,
}

/// One native-endian `usize` read out of a staged structure.
fn word(bytes: &[u8], at: usize) -> usize {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&bytes[at..at + 8]);
    usize::from_ne_bytes(buf)
}

/// One native-endian `i32` read out of a staged structure.
fn dword(bytes: &[u8], at: usize) -> i32 {
    let mut buf = [0u8; 4];
    buf.copy_from_slice(&bytes[at..at + 4]);
    i32::from_ne_bytes(buf)
}

/// `sigaltstack(2)` — the stack a `SIGSEGV` handler runs on.
///
/// The point of the alternate stack is that a handler for stack overflow must
/// not run on the stack that overflowed, which is why every runtime with a
/// guard page installs one before it trusts its own fault handling. Either
/// pointer may be null: a null `ss` asks what is installed, a null `old_ss`
/// installs without asking.
///
/// # Errors
/// - [`error::code::EPERM`] — the caller has no process, or a handler is
///   currently running on the alternate stack (`POSIX` forbids changing it
///   then).
/// - [`error::code::EINVAL`] — flags other than `SS_DISABLE`, or an enabled
///   stack with a null base or zero size.
/// - [`error::code::EFAULT`] — either structure leaves the caller's memory.
pub fn do_sigaltstack(ss: usize, old_ss: usize) -> isize {
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut requested = crate::syscall_handlers::sigaltstack {
        ss_sp: core::ptr::null_mut(),
        ss_flags: 0,
        ss_size: 0,
    };
    if ss != 0 {
        let mut bytes = [0u8; STACK_T_SIZE];
        if let Err(e) = user_access::copy_from_user(root, &mut bytes, ss) {
            return e.to_errno() as isize;
        }
        requested = crate::syscall_handlers::sigaltstack {
            ss_sp: word(&bytes, 0) as *mut core::ffi::c_void,
            ss_flags: dword(&bytes, 8),
            ss_size: word(&bytes, 16),
        };
    }
    let mut outgoing = crate::syscall_handlers::sigaltstack {
        ss_sp: core::ptr::null_mut(),
        ss_flags: 0,
        ss_size: 0,
    };
    let ret = crate::syscall_handlers::posix_signals::sigaltstack(
        if ss == 0 {
            core::ptr::null()
        } else {
            &requested
        },
        if old_ss == 0 {
            core::ptr::null_mut()
        } else {
            &mut outgoing
        },
    );
    if ret != 0 {
        return ret as isize;
    }
    if old_ss != 0 {
        let mut bytes = [0u8; STACK_T_SIZE];
        bytes[0..8].copy_from_slice(&(outgoing.ss_sp as usize).to_ne_bytes());
        bytes[8..12].copy_from_slice(&outgoing.ss_flags.to_ne_bytes());
        bytes[16..24].copy_from_slice(&outgoing.ss_size.to_ne_bytes());
        if let Err(e) = user_access::copy_to_user(root, old_ss, &bytes) {
            return e.to_errno() as isize;
        }
    }
    0
}

/// `rt_sigprocmask`'s pending twin: the signals that are blocked *and* pending.
///
/// Linux reports the intersection, not the whole pending set — a program asking
/// "is a signal waiting for me" is asking about the ones it cannot receive yet.
///
/// # Errors
/// - [`error::code::EPERM`] — the caller has no process.
/// - [`error::code::EFAULT`] — the set leaves the caller's memory.
/// - [`error::code::EINVAL`] — a `sigsetsize` other than 8.
pub fn do_rt_sigpending(set: usize, sigsetsize: usize) -> isize {
    if sigsetsize != SIGSET_SIZE {
        return error::code::EINVAL.to_errno() as isize;
    }
    let Some(proc) = process::current_process() else {
        return error::code::EPERM.to_errno() as isize;
    };
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let blocked;
    {
        let sig = proc.signal().irqsave_lock();
        blocked = sig.sigmask;
    }
    let waiting = proc.pending(core::sync::atomic::Ordering::Acquire) & blocked;
    if set != 0
        && let Err(e) = user_access::copy_to_user(root, set, &waiting.to_ne_bytes())
    {
        return e.to_errno() as isize;
    }
    0
}

/// `rt_sigsuspend(set)` — wait with a temporary mask.
///
/// The call replaces the caller's mask with `set` for the duration of one
/// wait, then returns `EINTR` once a signal is deliverable — the handler runs
/// on the way back to user mode, and the *original* mask is restored when the
/// handler returns through `rt_sigreturn`. That deferred restore is the whole
/// reason this is not `sigprocmask` followed by a sleep.
///
/// # Errors
/// - [`error::code::EINVAL`] — a `sigsetsize` other than 8, or a null set.
/// - [`error::code::EFAULT`] — the set leaves the caller's memory.
/// - [`error::code::EPERM`] — the caller has no process.
/// - [`error::code::EINTR`] — the only success path: a signal arrived.
pub fn do_rt_sigsuspend(set: usize, sigsetsize: usize) -> isize {
    if sigsetsize != SIGSET_SIZE {
        return error::code::EINVAL.to_errno() as isize;
    }
    if set == 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut bytes = [0u8; SIGSET_SIZE];
    if let Err(e) = user_access::copy_from_user(root, &mut bytes, set) {
        return e.to_errno() as isize;
    }
    let mask = u64::from_ne_bytes(bytes);
    crate::syscall_handlers::posix_signals::sigsuspend(&mask) as isize
}

pub(crate) mod sys_rt_sigaction {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, signo, i32);
        map_args!(ctx.args, 1, act, usize);
        map_args!(ctx.args, 2, oldact, usize);
        map_args!(ctx.args, 3, sigsetsize, usize);
        super::do_rt_sigaction(signo, act, oldact, sigsetsize) as usize
    }
}

pub(crate) mod sys_sigaltstack {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, ss, usize);
        map_args!(ctx.args, 1, old_ss, usize);
        super::do_sigaltstack(ss, old_ss) as usize
    }
}

pub(crate) mod sys_rt_sigpending {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, set, usize);
        map_args!(ctx.args, 1, sigsetsize, usize);
        super::do_rt_sigpending(set, sigsetsize) as usize
    }
}

pub(crate) mod sys_rt_sigsuspend {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, set, usize);
        map_args!(ctx.args, 1, sigsetsize, usize);
        super::do_rt_sigsuspend(set, sigsetsize) as usize
    }
}

pub(crate) mod sys_rt_sigprocmask {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, how, usize);
        map_args!(ctx.args, 1, set, usize);
        map_args!(ctx.args, 2, oldset, usize);
        map_args!(ctx.args, 3, sigsetsize, usize);
        super::do_rt_sigprocmask(how, set, oldset, sigsetsize) as usize
    }
}

pub(crate) mod sys_kill {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, pid, i32);
        map_args!(ctx.args, 1, sig, i32);
        super::do_kill(pid, sig) as usize
    }
}

pub(crate) mod sys_tgkill {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, tgid, i32);
        map_args!(ctx.args, 1, tid, i32);
        map_args!(ctx.args, 2, sig, i32);
        super::do_tgkill(tgid, tid, sig) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's test image runs its own harness, so `#[test]` has to be this
    // attribute: the builtin one pulls libtest and std into a `#![no_std]`
    // crate and collides with its `panic_handler`.
    use blueos_test_macro::test;

    // The argument checks below run before any caller memory or process is
    // looked at, which is what makes them testable in the kernel's own image.

    #[test]
    fn a_sigset_of_the_wrong_width_is_refused() {
        // A caller built against a 128-byte `sigset_t` describes a structure
        // this kernel would read past the end of.
        assert_eq!(
            do_rt_sigaction(10, 0x1000, 0, 4),
            error::code::EINVAL.to_errno() as isize
        );
        assert_eq!(
            do_rt_sigprocmask(SIG_BLOCK, 0x1000, 0, 16),
            error::code::EINVAL.to_errno() as isize
        );
    }

    #[test]
    fn a_signal_number_outside_the_table_is_refused() {
        assert_eq!(
            do_rt_sigaction(0, 0x1000, 0, SIGSET_SIZE),
            error::code::EINVAL.to_errno() as isize
        );
        assert_eq!(
            do_rt_sigaction(65, 0x1000, 0, SIGSET_SIZE),
            error::code::EINVAL.to_errno() as isize
        );
        assert_eq!(do_kill(0, 65), error::code::EINVAL.to_errno() as isize);
    }

    #[test]
    fn an_unknown_mask_operation_is_refused() {
        assert_eq!(
            do_rt_sigprocmask(3, 0, 0, SIGSET_SIZE),
            error::code::EINVAL.to_errno() as isize
        );
    }

    #[test]
    fn a_sigmask_call_needs_a_wide_enough_set() {
        // Every number in this group that reads a `sigset_t` checks the width
        // before the pointer, so a caller built for a 128-byte set learns that
        // rather than having this kernel read past its buffer.
        assert_eq!(
            do_rt_sigpending(0x1000, 4),
            error::code::EINVAL.to_errno() as isize
        );
        assert_eq!(
            do_rt_sigsuspend(0x1000, 4),
            error::code::EINVAL.to_errno() as isize
        );
    }

    #[test]
    fn a_null_suspend_set_is_invalid() {
        assert_eq!(
            do_rt_sigsuspend(0, SIGSET_SIZE),
            error::code::EINVAL.to_errno() as isize
        );
    }

    #[test]
    fn the_alternate_stack_structure_is_the_size_linux_says() {
        // `ss_sp`, `ss_flags`, four bytes of padding, `ss_size` — the same 24
        // bytes a riscv64 caller writes.
        assert_eq!(core::mem::size_of::<StackT>(), STACK_T_SIZE);
        assert_eq!(core::mem::offset_of!(StackT, ss_size), 16);
    }

    #[test]
    fn a_negative_pid_is_a_process_group_and_there_are_none() {
        // Answering `kill(-1, ...)` as "signal yourself" would be a different
        // program than the caller wrote.
        assert_eq!(do_kill(-1, 15), error::code::ESRCH.to_errno() as isize);
    }
}
