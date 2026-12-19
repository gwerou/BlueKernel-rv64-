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

// BlueOS signal syscalls: handler table, alternate stack, pending mask,
// sigsuspend / sigtimedwait and rt_sigqueueinfo's self/process targeting.
// All user pointers arrive here already staged into kernel memory on rv64.

use super::{
    posix_timers::{monotonic_time_ns, ticks_from_ns, timespec_to_ns},
    sigaltstack, siginfo_t,
};
use crate::{
    process::{self, current_process, signal_bit, SignalAction},
    sync::atomic_wait::atomic_wait as wait_atomic,
    time::Tick,
};
use core::{ffi::c_int, ptr, sync::atomic::Ordering};
use libc::{c_long, EAGAIN, EINTR, EINVAL, EPERM, ESRCH};

const SIG_BLOCK: c_int = 0;
const SIG_UNBLOCK: c_int = 1;
const SIG_SETMASK: c_int = 2;

const SS_ONSTACK: c_int = 1;
const SS_DISABLE: c_int = 2;

const UNBLOCKABLE_MASK: u64 = (1u64 << (9 - 1)) | (1u64 << (19 - 1));

/// Same as [`signalaction`] with the validated signal number.
pub(crate) fn signalaction_for(signum: c_int, act: *const u64, oact: *mut u64) -> c_int {
    let Some(proc) = current_process() else {
        return -(EPERM as c_int);
    };
    let new_action: Option<SignalAction> = if !act.is_null() {
        // SAFETY: see `signalaction`.
        unsafe {
            let raw_handler = ptr::read_unaligned(act) as usize;
            let handler = process::normalize_signal_handler(raw_handler);
            let flags = ptr::read_unaligned(act.add(1)) as u32;
            let restorer = ptr::read_unaligned(act.add(2)) as usize;
            let mask = ptr::read_unaligned(act.add(3));
            if (signum == 9 || signum == 19)
                && handler != process::SIG_DFL_HANDLER
                && handler != process::SIG_IGN_HANDLER
            {
                return -(EINVAL as c_int);
            }
            Some(SignalAction {
                sa_handler: handler,
                sa_mask: mask & !UNBLOCKABLE_MASK,
                sa_flags: flags,
                sa_restorer: restorer,
            })
        }
    } else {
        None
    };
    let mut sig = proc.signal().irqsave_lock();
    let old = sig.sigaction[signum as usize];
    if !oact.is_null() {
        // SAFETY: `oact` is valid for 4 u64 writes (user pointer on aarch64,
        // kernel staging buffer on rv64).
        unsafe {
            ptr::write_unaligned(
                oact,
                process::reported_signal_handler(old.sa_handler) as u64,
            );
            ptr::write_unaligned(oact.add(1), old.sa_flags as u64);
            ptr::write_unaligned(oact.add(2), old.sa_restorer as u64);
            ptr::write_unaligned(oact.add(3), old.sa_mask);
        }
    }
    if let Some(action) = new_action {
        sig.sigaction[signum as usize] = action;
    }
    0
}

pub(crate) fn sigaltstack(ss: *const sigaltstack, old_ss: *mut sigaltstack) -> c_int {
    let Some(proc) = current_process() else {
        return -(EPERM as c_int);
    };
    let mut sig = proc.signal().irqsave_lock();
    if !old_ss.is_null() {
        let reported_flags = if sig.altstack_onstack {
            SS_ONSTACK
        } else if sig.altstack_flags & SS_DISABLE != 0 || sig.altstack_size == 0 {
            SS_DISABLE
        } else {
            0
        };
        let old = super::sigaltstack {
            ss_sp: sig.altstack_sp as *mut libc::c_void,
            ss_flags: reported_flags,
            ss_size: sig.altstack_size,
        };
        // SAFETY: pointer valid for one `sigaltstack` write.
        unsafe { ptr::write_unaligned(old_ss, old) };
    }
    if !ss.is_null() {
        // POSIX: changing or disabling the alternate stack while a handler is
        // running on it is not permitted (querying with `ss == NULL` is).
        if sig.altstack_onstack {
            return -(EPERM as c_int);
        }
        // SAFETY: pointer valid for one `sigaltstack` read.
        let req = unsafe { ptr::read_unaligned(ss) };
        if req.ss_flags & !SS_DISABLE != 0 {
            return -(EINVAL as c_int);
        }
        if req.ss_flags & SS_DISABLE != 0 {
            sig.altstack_sp = 0;
            sig.altstack_size = 0;
            sig.altstack_flags = SS_DISABLE;
        } else {
            if req.ss_sp.is_null() || req.ss_size == 0 {
                return -(EINVAL as c_int);
            }
            sig.altstack_sp = req.ss_sp as usize;
            sig.altstack_size = req.ss_size;
            sig.altstack_flags = 0;
        }
    }
    0
}

pub(crate) fn sigpending(set: *mut u64) -> c_int {
    let Some(proc) = current_process() else {
        return -(EPERM as c_int);
    };
    let sig = proc.signal().irqsave_lock();
    let pending = sig.sigpending;
    drop(sig);
    if !set.is_null() {
        // SAFETY: valid for one u64 write.
        unsafe { ptr::write_unaligned(set, pending) };
    }
    0
}

pub(crate) fn sigprocmask(how: c_int, set: *const u64, oldset: *mut u64) -> c_int {
    let Some(proc) = current_process() else {
        return -(EPERM as c_int);
    };
    if !matches!(how, SIG_BLOCK | SIG_UNBLOCK | SIG_SETMASK) {
        return -(EINVAL as c_int);
    }
    let set_mask = if !set.is_null() {
        // SAFETY: valid for one u64 read.
        unsafe { ptr::read_unaligned(set) }
    } else {
        0
    } & !UNBLOCKABLE_MASK;
    let mut sig = proc.signal().irqsave_lock();
    let old = sig.sigmask;
    if !oldset.is_null() {
        // SAFETY: valid for one u64 write.
        unsafe { ptr::write_unaligned(oldset, old) };
    }
    if !set.is_null() {
        match how {
            SIG_BLOCK => sig.sigmask |= set_mask,
            SIG_UNBLOCK => sig.sigmask &= !set_mask,
            SIG_SETMASK => sig.sigmask = set_mask,
            _ => return -(EINVAL as c_int),
        }
    }
    sig.sigmask &= !UNBLOCKABLE_MASK;
    0
}

pub(crate) fn sigqueueinfo(tid: c_int, sig: c_int, _info: *const core::ffi::c_void) -> c_int {
    if !(1..=63).contains(&sig) {
        return -(EINVAL as c_int);
    }
    let Some(proc) = current_process() else {
        return -(EPERM as c_int);
    };
    let my_pid = proc.pid().0 as c_int;
    let cur_tid = crate::thread::Thread::id(crate::scheduler::current_thread_ref()) as c_int;
    if tid == my_pid || tid == cur_tid || tid == 0 {
        process::queue_pending_signal(&proc, sig);
        return 0;
    }
    if tid > 0 && process::queue_pending_signal_to_pid(tid as u32, sig) {
        return 0;
    }
    -(ESRCH as c_int)
}

pub(crate) fn sigsuspend(set: *const u64) -> c_long {
    let Some(proc) = current_process() else {
        return -(EPERM as c_long);
    };
    let new_mask = if set.is_null() {
        return -(EINVAL as c_long);
    } else {
        // SAFETY: valid for one u64 read (staged or raw user pointer).
        (unsafe { ptr::read_unaligned(set) }) & !UNBLOCKABLE_MASK
    };
    let waker = proc.signal_waker();
    {
        let mut sig = proc.signal().irqsave_lock();
        let old = sig.sigmask;
        sig.sigmask = new_mask;
        sig.deferred_restore_mask = old;
        sig.deferred_restore_valid = true;
    }
    loop {
        let observed = waker.load(Ordering::Acquire);
        {
            let sig = proc.signal().irqsave_lock();
            let deliverable = sig.sigpending & !sig.sigmask;
            if deliverable != 0 {
                // Leave the temporary mask and deferred old mask in place;
                // trap return delivers the handler and restores old on return.
                return -(EINTR as c_long);
            }
        }
        let _wait = wait_atomic(waker, observed, Tick::MAX);
    }
}

pub(crate) fn sigtimedwait(
    set: *const u64,
    info: *mut siginfo_t,
    timeout: *const libc::timespec,
) -> c_long {
    let Some(proc) = current_process() else {
        return -(EPERM as c_long);
    };
    let wait_mask = if set.is_null() {
        return -(EINVAL as c_long);
    } else {
        // SAFETY: valid for one u64 read.
        unsafe { ptr::read_unaligned(set) }
    };
    let deadline_ns = if timeout.is_null() {
        None
    } else {
        // SAFETY: valid for one `timespec` read.
        let ts = unsafe { ptr::read_unaligned(timeout) };
        let timeout_ns = match timespec_to_ns(&ts) {
            Ok(ns) if ns >= 0 => ns,
            Ok(_) => return -(EINVAL as c_long),
            Err(e) => return e,
        };
        if timeout_ns == 0 {
            // Still consume an already-pending signal below; otherwise EAGAIN.
            Some(monotonic_time_ns())
        } else {
            Some(monotonic_time_ns().saturating_add(timeout_ns))
        }
    };
    let waker = proc.signal_waker();
    loop {
        let observed = waker.load(Ordering::Acquire);
        {
            let mut sig = proc.signal().irqsave_lock();
            let matching = sig.sigpending & wait_mask & !sig.sigmask;
            if matching != 0 {
                let signo = (1..=63)
                    .find(|s| matching & signal_bit(*s) != 0)
                    .unwrap_or(0);
                sig.sigpending &= !signal_bit(signo);
                drop(sig);
                if !info.is_null() {
                    let pid = proc.pid().0 as c_int;
                    write_siginfo(info, signo as c_int, pid);
                }
                return signo as c_long;
            }
        }
        let timeout_ticks = match deadline_ns {
            None => Tick::MAX,
            Some(deadline) => {
                let now = monotonic_time_ns();
                if now >= deadline {
                    return -(EAGAIN as c_long);
                }
                Tick(ticks_from_ns(deadline - now).max(1))
            }
        };
        let _wait = wait_atomic(waker, observed, timeout_ticks);
    }
}

fn write_siginfo(info: *mut siginfo_t, signo: c_int, pid: c_int) {
    // SAFETY: buffer is `size_of::<siginfo_t>()` bytes (user pointer on
    // aarch64, kernel staging buffer on rv64).
    unsafe {
        let bytes =
            core::slice::from_raw_parts_mut(info.cast::<u8>(), core::mem::size_of::<siginfo_t>());
        bytes.fill(0);
        let words = info.cast::<c_int>();
        ptr::write_unaligned(words, signo);
        ptr::write_unaligned(words.add(1), 0); // si_errno
        ptr::write_unaligned(words.add(2), 0); // si_code = SI_USER
        ptr::write_unaligned(words.add(3), 0); // __pad0
                                               // First member of the Linux `_sifields` union for SI_USER: si_pid and
                                               // si_uid; the remaining bytes stay zero.
        ptr::write_unaligned(words.add(4), pid);
        ptr::write_unaligned(words.add(5), 0);
    }
}
