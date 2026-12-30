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

// POSIX timers backed by a small kernel worker thread. Each timer records the
// owning process, clock, signal and deadline; when it expires the worker queues
// the signal on the process (the same path `RtSigQueueInfo` uses) and re-arms
// periodic timers, accumulating overruns.

use crate::{
    error::code,
    process::{
        self, current_process, Pid, Process, ProcessManager, SignalState, SIG_IGN_HANDLER,
        USER_SIG_IGN,
    },
    scheduler,
    sync::{atomic_wait, atomic_wake},
    thread::{self, Builder, Entry, Thread},
    time,
};
use alloc::collections::BTreeMap;
use blueos_kconfig::CONFIG_TICKS_PER_SECOND;
use core::{
    sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering},
    time::Duration,
};
use libc::{
    c_int, c_long, clockid_t, itimerspec, sigevent, time_t, timer_t, timespec, EINTR, EINVAL,
};

const SIGEV_SIGNAL: c_int = 0;
const SIGEV_NONE: c_int = 1;
const SIGALRM: c_int = 14;

pub const TIMER_ABSTIME: c_int = 1;
const NS_PER_SEC: i64 = 1_000_000_000;

pub(crate) const CLOCK_REALTIME: clockid_t = 0;
pub(crate) const CLOCK_MONOTONIC: clockid_t = 1;
pub(crate) const CLOCK_PROCESS_CPUTIME_ID: clockid_t = 2;
pub(crate) const CLOCK_THREAD_CPUTIME_ID: clockid_t = 3;

// Global realtime offset.
use crate::sync::spinlock::SpinLock;
#[cfg(target_has_atomic = "64")]
use core::sync::atomic::AtomicI64;

#[cfg(target_has_atomic = "64")]
static REALTIME_OFFSET_NS: AtomicI64 = AtomicI64::new(0);
#[cfg(not(target_has_atomic = "64"))]
static REALTIME_OFFSET_NS: SpinLock<i64> = SpinLock::new(0);

fn duration_to_ns_saturated(d: Duration) -> i64 {
    let nanos = d.as_nanos();
    if nanos > i64::MAX as u128 {
        i64::MAX
    } else {
        nanos as i64
    }
}

fn thread_cpu_cycles(thread: &Thread) -> u64 {
    #[cfg(thread_stats)]
    {
        let mut total = thread.get_cycles();
        // Include the cycles accumulated since the thread started running.
        let now = time::current_clock_cycles();
        total = total.saturating_add(now.saturating_sub(thread.start_cycles()));
        total
    }
    #[cfg(not(thread_stats))]
    {
        // Fallback when per-thread cycle accounting is disabled.
        let _ = thread;
        time::current_clock_cycles()
    }
}

fn thread_cpu_time_ns(thread: &Thread) -> i64 {
    let dur = time::from_clock_cycles(thread_cpu_cycles(thread));
    duration_to_ns_saturated(dur)
}

pub(crate) fn current_thread_cpu_time_ns() -> i64 {
    let current = scheduler::current_thread();
    thread_cpu_time_ns(&current)
}

pub(crate) fn current_process_cpu_time_ns() -> i64 {
    // calling thread's CPU time as the process-wide accounting(aka. think an not multi-threaded process).
    current_thread_cpu_time_ns()
}

pub(crate) fn monotonic_time_ns() -> i64 {
    let cycles = time::current_clock_cycles();
    let dur = time::from_clock_cycles(cycles);
    duration_to_ns_saturated(dur)
}

pub(crate) fn realtime_time_ns() -> i64 {
    #[cfg(target_has_atomic = "64")]
    let offset = REALTIME_OFFSET_NS.load(Ordering::Relaxed);
    #[cfg(not(target_has_atomic = "64"))]
    let offset = *REALTIME_OFFSET_NS.lock();
    monotonic_time_ns().saturating_add(offset)
}

pub(crate) fn realtime_offset_ns() -> i64 {
    #[cfg(target_has_atomic = "64")]
    let offset = REALTIME_OFFSET_NS.load(Ordering::Relaxed);
    #[cfg(not(target_has_atomic = "64"))]
    let offset = *REALTIME_OFFSET_NS.lock();
    offset
}

pub(crate) fn set_realtime_offset_ns(offset: i64) {
    #[cfg(target_has_atomic = "64")]
    REALTIME_OFFSET_NS.store(offset, Ordering::Relaxed);
    #[cfg(not(target_has_atomic = "64"))]
    {
        *REALTIME_OFFSET_NS.lock() = offset;
    }
}

fn ns_to_timespec(total_ns: i64) -> timespec {
    let mut seconds = total_ns / NS_PER_SEC;
    let mut nanoseconds = total_ns % NS_PER_SEC;
    if nanoseconds < 0 {
        seconds -= 1;
        nanoseconds += NS_PER_SEC;
    }
    timespec {
        tv_sec: seconds as time_t,
        tv_nsec: nanoseconds as c_long,
    }
}

pub(crate) fn timespec_to_ns(ts: &timespec) -> Result<i64, c_long> {
    // Valid nanoseconds fit in 31 bits. Reading the low 32 bits keeps binaries
    // built against the old pre-LP64 Rust std (whose `timespec.tv_nsec` was a
    // 32-bit field followed by padding) working: the old struct's 16-byte slot
    // is otherwise identical to the LP64 layout.
    let tv_nsec = ts.tv_nsec as i32;
    if tv_nsec < 0 || tv_nsec as i64 >= NS_PER_SEC {
        return Err(-EINVAL as c_long);
    }
    let seconds = ts.tv_sec as i64;
    let nanos = tv_nsec as i64;
    seconds
        .checked_mul(NS_PER_SEC)
        .and_then(|base| base.checked_add(nanos))
        .ok_or(-EINVAL as c_long)
}

pub(crate) fn ticks_from_ns(ns: i64) -> usize {
    if ns <= 0 {
        return 0;
    }
    let ticks_per_second = CONFIG_TICKS_PER_SECOND as i64;
    let seconds = ns / NS_PER_SEC;
    let nanos = ns % NS_PER_SEC;

    let ticks_from_seconds = seconds.saturating_mul(ticks_per_second);
    let fractional = (nanos
        .saturating_mul(ticks_per_second)
        .saturating_add(NS_PER_SEC - 1))
        / NS_PER_SEC;

    let total = ticks_from_seconds.saturating_add(fractional);
    match usize::try_from(total) {
        Ok(val) => val,
        Err(_) => usize::MAX,
    }
}

fn sleep_for_ticks(ticks: usize) {
    if ticks == 0 {
        scheduler::yield_me();
    } else {
        scheduler::suspend_me_for::<()>(time::Tick(ticks), None);
    }
}

pub(crate) fn is_supported_clock_id(clock_id: clockid_t) -> bool {
    matches!(
        clock_id,
        CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_PROCESS_CPUTIME_ID | CLOCK_THREAD_CPUTIME_ID
    )
}

pub(crate) fn clock_gettime(clk_id: clockid_t, tp: *mut timespec) -> c_long {
    if tp.is_null() {
        return -EINVAL as c_long;
    }
    if !is_supported_clock_id(clk_id) {
        return -EINVAL as c_long;
    }
    let time_ns: i64 = match clk_id {
        CLOCK_REALTIME => realtime_time_ns(),
        CLOCK_MONOTONIC => monotonic_time_ns(),
        CLOCK_PROCESS_CPUTIME_ID => current_process_cpu_time_ns(),
        CLOCK_THREAD_CPUTIME_ID => current_thread_cpu_time_ns(),
        _ => monotonic_time_ns(),
    };
    let ts = ns_to_timespec(time_ns);
    unsafe {
        // Zero the whole ABI object first so tail padding in `timespec` is
        // deterministic before user_stage copies all 16 bytes to userspace.
        core::ptr::write_bytes(tp.cast::<u8>(), 0, core::mem::size_of::<timespec>());
        core::ptr::write(core::ptr::addr_of_mut!((*tp).tv_sec), ts.tv_sec);
        core::ptr::write(core::ptr::addr_of_mut!((*tp).tv_nsec), ts.tv_nsec);
    }
    0
}

// don't allow set CLOCK_MONOTONIC, CLOCK_PROCESS_CPUTIME_ID, CLOCK_THREAD_CPUTIME_ID
pub(crate) fn clock_settime(clk_id: clockid_t, tp: *const timespec) -> c_long {
    if tp.is_null() {
        return -EINVAL as c_long;
    }
    if clk_id != CLOCK_REALTIME {
        return -EINVAL as c_long;
    }
    let requested = unsafe { &*tp };
    let target_ns = match timespec_to_ns(requested) {
        Ok(ns) => ns,
        Err(errno) => return errno,
    };
    let monotonic_ns = monotonic_time_ns();
    set_realtime_offset_ns(target_ns.saturating_sub(monotonic_ns));
    0
}

fn validate_clock_for_sleep(clock_id: clockid_t) -> bool {
    matches!(clock_id, CLOCK_MONOTONIC | CLOCK_REALTIME)
}

fn remaining_ns_for_relative(target: &timespec) -> Result<i64, c_long> {
    let ns = timespec_to_ns(target)?;
    if ns < 0 {
        return Err(-EINVAL as c_long);
    }
    Ok(ns)
}

fn clear_remaining_time(rmtp: *mut timespec) {
    if rmtp.is_null() {
        return;
    }
    unsafe {
        (*rmtp).tv_sec = 0;
        (*rmtp).tv_nsec = 0;
    }
}

fn write_remaining_time(rmtp: *mut timespec, remaining_ns: i64) {
    if rmtp.is_null() {
        return;
    }
    let remaining = ns_to_timespec(remaining_ns.max(0));
    unsafe {
        *rmtp = remaining;
    }
}

/// A pending, unblocked signal with a real action interrupts interruptible
/// sleeps. `SIG_IGN` is discarded by the kernel and must not wake a sleeper.
///
/// `pending` is passed in because it lives in an atomic on the process rather
/// than in `SignalState` — see `Process::pending`.
fn has_deliverable_signal_state(sig: &SignalState, pending: u64) -> bool {
    let pending = pending & !sig.sigmask;
    if pending == 0 {
        return false;
    }
    for signo in 1..=63 {
        if pending & process::signal_bit(signo) == 0 {
            continue;
        }
        let handler = sig.sigaction[signo as usize].sa_handler;
        if handler != SIG_IGN_HANDLER && handler != USER_SIG_IGN {
            return true;
        }
    }
    false
}

fn has_deliverable_signal(proc: &Process) -> bool {
    // One atomic read decides the asleep case: a sleeper wakes on every tick,
    // and most of those ticks have nothing to deliver, so the lock is only
    // taken when the mask says there is something behind it.
    let pending = proc.pending(Ordering::Relaxed);
    if pending == 0 {
        return false;
    }
    let sig = proc.signal().irqsave_lock();
    has_deliverable_signal_state(&sig, pending)
}

enum SleepTarget {
    /// A relative request, pinned to a monotonic deadline at entry.
    RelativeDeadline(i64),
    /// An absolute request on `clock_id`; re-evaluated against that clock so a
    /// CLOCK_REALTIME set jump is reflected in the remaining time.
    Absolute { clock_id: clockid_t, target_ns: i64 },
}

impl SleepTarget {
    fn remaining_ns(&self) -> i64 {
        match *self {
            Self::RelativeDeadline(deadline) => deadline.saturating_sub(monotonic_time_ns()),
            Self::Absolute {
                clock_id,
                target_ns,
            } => {
                let now_ns = match clock_id {
                    CLOCK_REALTIME => realtime_time_ns(),
                    CLOCK_MONOTONIC => monotonic_time_ns(),
                    _ => monotonic_time_ns(),
                };
                target_ns.saturating_sub(now_ns)
            }
        }
    }
}

pub(crate) fn clock_nanosleep(
    clock_id: clockid_t,
    flags: c_int,
    rqtp: *const timespec,
    rmtp: *mut timespec,
) -> c_long {
    if rqtp.is_null() {
        return -EINVAL as c_long;
    }
    if !validate_clock_for_sleep(clock_id) {
        return -EINVAL as c_long;
    }
    let supported_flags = TIMER_ABSTIME;
    if flags & !supported_flags != 0 {
        return -EINVAL as c_long;
    }
    let request = unsafe { &*rqtp };
    let target = if (flags & TIMER_ABSTIME) != 0 {
        match timespec_to_ns(request) {
            Ok(target_ns) => SleepTarget::Absolute {
                clock_id,
                target_ns,
            },
            Err(errno) => return errno,
        }
    } else {
        match remaining_ns_for_relative(request) {
            Ok(ns) => SleepTarget::RelativeDeadline(monotonic_time_ns().saturating_add(ns)),
            Err(errno) => return errno,
        }
    };
    if target.remaining_ns() <= 0 {
        clear_remaining_time(rmtp);
        return 0;
    }
    let proc = current_process();
    loop {
        let remaining_ns = target.remaining_ns();
        if remaining_ns <= 0 {
            clear_remaining_time(rmtp);
            return 0;
        }
        let ticks = ticks_from_ns(remaining_ns).max(1);
        let interrupted = if let Some(proc) = proc.as_ref() {
            let waker = proc.signal_waker();
            let observed = waker.load(Ordering::Acquire);
            if has_deliverable_signal(proc) {
                true
            } else {
                match atomic_wait(waker, observed, time::Tick(ticks)) {
                    Err(code::ETIMEDOUT) => false,
                    Ok(()) => has_deliverable_signal(proc),
                    // The generation changed between the snapshot and the
                    // wait (or another waiter was woken); re-check the signal
                    // set and deadline without treating that as a timeout.
                    Err(_) => false,
                }
            }
        } else {
            sleep_for_ticks(ticks);
            false
        };
        if interrupted {
            let remaining_ns = target.remaining_ns();
            if remaining_ns <= 0 {
                clear_remaining_time(rmtp);
                return 0;
            }
            write_remaining_time(rmtp, remaining_ns);
            return -EINTR as c_long;
        }
    }
}

#[derive(Copy, Clone, Default)]
#[repr(C)]
struct SigEventHead {
    sigev_value: usize,
    sigev_signo: c_int,
    sigev_notify: c_int,
}

struct PosixTimer {
    owner_pid: u32,
    clock_id: clockid_t,
    signo: c_int,
    notify: c_int,
    interval_ns: i64,
    deadline_ns: i64,
    armed: bool,
    overrun: c_int,
}

static POSIX_TIMERS: SpinLock<BTreeMap<timer_t, PosixTimer>> = SpinLock::new(BTreeMap::new());
static TIMER_WAKER: AtomicUsize = AtomicUsize::new(0);
static WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static NEXT_TIMER_ID: AtomicI32 = AtomicI32::new(1);

fn clock_now_ns(clock_id: clockid_t) -> i64 {
    match clock_id {
        CLOCK_REALTIME => realtime_time_ns(),
        _ => monotonic_time_ns(),
    }
}

fn wake_worker() {
    TIMER_WAKER.fetch_add(1, Ordering::Release);
    let _wake = atomic_wake(&TIMER_WAKER, usize::MAX);
}

fn ensure_worker() {
    if WORKER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let _ = Builder::new(Entry::C(posix_timer_worker)).start();
    }
}

extern "C" fn posix_timer_worker() {
    loop {
        let observed = TIMER_WAKER.load(Ordering::Acquire);
        let mut due: alloc::vec::Vec<(timer_t, u32, c_int)> = alloc::vec::Vec::new();
        let mut next_deadline_ns: Option<i64> = None;
        {
            let now_mono = monotonic_time_ns();
            let now_real = realtime_time_ns();
            let mut timers = POSIX_TIMERS.irqsave_lock();
            for (&timer_id, timer) in timers.iter_mut() {
                if !timer.armed {
                    continue;
                }
                let now = if timer.clock_id == CLOCK_REALTIME {
                    now_real
                } else {
                    now_mono
                };
                if timer.deadline_ns <= now {
                    if timer.notify == SIGEV_SIGNAL && timer.signo > 0 {
                        due.push((timer_id, timer.owner_pid, timer.signo));
                    }
                    if timer.interval_ns > 0 {
                        let missed = (now - timer.deadline_ns) / timer.interval_ns;
                        let overrun_add = missed.min(c_int::MAX as i64) as c_int;
                        timer.overrun = timer.overrun.saturating_add(overrun_add);
                        let step = timer.interval_ns.saturating_mul(missed.saturating_add(1));
                        timer.deadline_ns = timer.deadline_ns.saturating_add(step);
                    } else {
                        timer.armed = false;
                        timer.deadline_ns = 0;
                    }
                }
                if timer.armed {
                    let remaining = timer.deadline_ns.saturating_sub(now).max(1);
                    next_deadline_ns = Some(match next_deadline_ns {
                        Some(cur) => cur.min(remaining),
                        None => remaining,
                    });
                }
            }
        }
        for (timer_id, pid, signo) in due {
            if let Some(proc) = ProcessManager::get().process_table().get(Pid(pid)) {
                let bit = process::signal_bit(signo);
                let already_pending = proc.pending(Ordering::Relaxed) & bit != 0;
                process::queue_pending_signal(&proc, signo);
                if already_pending {
                    let mut timers = POSIX_TIMERS.irqsave_lock();
                    if let Some(timer) = timers.get_mut(&timer_id) {
                        timer.overrun = timer.overrun.saturating_add(1);
                    }
                }
            }
        }
        let timeout = match next_deadline_ns {
            Some(ns) => time::Tick(ticks_from_ns(ns).max(1)),
            None => time::Tick::MAX,
        };
        let _wait = atomic_wait(&TIMER_WAKER, observed, timeout);
    }
}

pub(crate) fn timer_create(
    clock_id: clockid_t,
    evp: *const sigevent,
    timerid: *mut timer_t,
) -> c_long {
    if timerid.is_null() {
        return -EINVAL as c_long;
    }
    if !matches!(clock_id, CLOCK_REALTIME | CLOCK_MONOTONIC) {
        return -EINVAL as c_long;
    }
    let (signo, notify) = if evp.is_null() {
        (SIGALRM, SIGEV_SIGNAL)
    } else {
        // SAFETY: caller passes a readable `sigevent`; the staged user path
        // copies the head into a kernel buffer before calling us.
        let head = unsafe { core::ptr::read_unaligned(evp.cast::<SigEventHead>()) };
        match head.sigev_notify {
            SIGEV_SIGNAL => {
                if !(1..=63).contains(&head.sigev_signo) {
                    return -EINVAL as c_long;
                }
                (head.sigev_signo, SIGEV_SIGNAL)
            }
            SIGEV_NONE => (0, SIGEV_NONE),
            _ => return -EINVAL as c_long,
        }
    };
    let Some(proc) = current_process() else {
        return -EINVAL as c_long;
    };
    let id = NEXT_TIMER_ID.fetch_add(1, Ordering::Relaxed);
    if id <= 0 {
        return -EINVAL as c_long;
    }
    ensure_worker();
    POSIX_TIMERS.irqsave_lock().insert(
        id,
        PosixTimer {
            owner_pid: proc.pid().0,
            clock_id,
            signo,
            notify,
            interval_ns: 0,
            deadline_ns: 0,
            armed: false,
            overrun: 0,
        },
    );
    // SAFETY: non-null and points at a valid `timer_t`.
    unsafe { *timerid = id };
    0
}

pub(crate) fn timer_delete(timerid: timer_t) -> c_long {
    let removed = POSIX_TIMERS.irqsave_lock().remove(&timerid);
    if removed.is_none() {
        return -EINVAL as c_long;
    }
    wake_worker();
    0
}

pub(crate) fn timer_getoverrun(timerid: timer_t) -> c_long {
    let timers = POSIX_TIMERS.irqsave_lock();
    match timers.get(&timerid) {
        Some(timer) => timer.overrun as c_long,
        None => -EINVAL as c_long,
    }
}

/// Remaining time until the next expiry for a timer described by
/// `deadline_ns` / `interval_ns` at `now_ns`.
///
/// POSIX `timer_gettime` reports the time until the next expiration, not a
/// negative or zero delta for an expiry the worker hasn't advanced yet. Once
/// the stored deadline is in the past, project periodic timers forward to the
/// first strictly-future tick without mutating signal/overrun state.
fn remaining_until_next_expiry(deadline_ns: i64, interval_ns: i64, now_ns: i64) -> i64 {
    if deadline_ns > now_ns {
        return deadline_ns.saturating_sub(now_ns);
    }
    if interval_ns <= 0 {
        return 0;
    }
    let elapsed = now_ns.saturating_sub(deadline_ns);
    interval_ns.saturating_sub(elapsed % interval_ns)
}

pub(crate) fn timer_gettime(timerid: timer_t, value: *mut itimerspec) -> c_long {
    if value.is_null() {
        return -EINVAL as c_long;
    }
    let timers = POSIX_TIMERS.irqsave_lock();
    let Some(timer) = timers.get(&timerid) else {
        return -EINVAL as c_long;
    };
    let remaining = if timer.armed {
        remaining_until_next_expiry(
            timer.deadline_ns,
            timer.interval_ns,
            clock_now_ns(timer.clock_id),
        )
    } else {
        0
    };
    let out = itimerspec {
        it_interval: ns_to_timespec(timer.interval_ns),
        it_value: ns_to_timespec(remaining),
    };
    unsafe { *value = out };
    0
}

pub(crate) fn timer_settime(
    timerid: timer_t,
    flags: c_int,
    value: *const itimerspec,
    ovalue: *mut itimerspec,
) -> c_long {
    if value.is_null() {
        return -EINVAL as c_long;
    }
    if flags & !TIMER_ABSTIME != 0 {
        return -EINVAL as c_long;
    }
    let requested = unsafe { &*value };
    let interval_ns = match timespec_to_ns(&requested.it_interval) {
        Ok(ns) if ns >= 0 => ns,
        Ok(_) => return -EINVAL as c_long,
        Err(errno) => return errno,
    };
    let value_ns = match timespec_to_ns(&requested.it_value) {
        Ok(ns) if ns >= 0 => ns,
        Ok(_) => return -EINVAL as c_long,
        Err(errno) => return errno,
    };
    let mut timers = POSIX_TIMERS.irqsave_lock();
    let Some(timer) = timers.get_mut(&timerid) else {
        return -EINVAL as c_long;
    };
    let now = clock_now_ns(timer.clock_id);
    if !ovalue.is_null() {
        let old_remaining = if timer.armed {
            remaining_until_next_expiry(timer.deadline_ns, timer.interval_ns, now)
        } else {
            0
        };
        let old = itimerspec {
            it_interval: ns_to_timespec(timer.interval_ns),
            it_value: ns_to_timespec(old_remaining),
        };
        unsafe { *ovalue = old };
    }
    timer.interval_ns = interval_ns;
    timer.overrun = 0;
    if value_ns == 0 {
        timer.armed = false;
        timer.deadline_ns = 0;
    } else {
        timer.deadline_ns = if flags & TIMER_ABSTIME != 0 {
            value_ns
        } else {
            now.saturating_add(value_ns)
        };
        timer.armed = true;
    }
    drop(timers);
    wake_worker();
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    #[test]
    fn remaining_time_is_positive_for_periodic_timers_at_or_after_deadline() {
        assert_eq!(remaining_until_next_expiry(1_000, 200, 900), 100);
        assert_eq!(remaining_until_next_expiry(1_000, 200, 1_000), 200);
        assert_eq!(remaining_until_next_expiry(1_000, 200, 1_050), 150);
        assert_eq!(remaining_until_next_expiry(1_000, 200, 1_200), 200);
        assert_eq!(remaining_until_next_expiry(1_000, 0, 1_050), 0);
        assert_eq!(remaining_until_next_expiry(1_000, 200, 1_350), 50);
    }

    #[test]
    fn deliverable_signal_honors_mask_and_ignore() {
        let mut sig = SignalState::new();
        let pending = process::signal_bit(libc::SIGALRM);
        assert!(has_deliverable_signal_state(&sig, pending));

        sig.sigmask = process::signal_bit(libc::SIGALRM);
        assert!(!has_deliverable_signal_state(&sig, pending));

        sig.sigmask = 0;
        sig.sigaction[libc::SIGALRM as usize].sa_handler = SIG_IGN_HANDLER;
        assert!(!has_deliverable_signal_state(&sig, pending));

        sig.sigaction[libc::SIGALRM as usize].sa_handler = 0x1000;
        assert!(has_deliverable_signal_state(&sig, pending));
        sig.sigaction[libc::SIGALRM as usize].sa_handler = USER_SIG_IGN;
        assert!(!has_deliverable_signal_state(&sig, pending));

        // A mask in the process rather than in `SignalState` is the only
        // input that can make an empty set look deliverable, and it does not.
        assert!(!has_deliverable_signal_state(&sig, 0));
    }
}
