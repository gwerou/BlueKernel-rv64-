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

//! Resource accounting on the Linux table: `prlimit64(2)`, `getrusage(2)` and
//! `times(2)`.
//!
//! Each of the three already had its numbers in the kernel — the per-process
//! limit table, the per-thread CPU cycle counter and the boot-relative tick
//! counter — and what was missing was the transport and the Linux struct:
//!
//! * `prlimit64` is `getrlimit`/`setrlimit` with the limit pair passed in
//!   caller memory and the target process named by pid. `pid == 0` is the
//!   caller; a positive pid is looked up in the process table and `ESRCH`
//!   when it is gone. A null `new_limit` only reads, a null `old_limit` only
//!   writes, both null only validates the resource number — exactly the
//!   atomicity `prlimit(2)` promises.
//! * `getrusage` reports the CPU time the thread counter holds: `RUSAGE_THREAD`
//!   and `RUSAGE_SELF` get the calling thread's user time, because process-wide
//!   accounting across threads does not exist yet; kernel time is not tracked
//!   at all (this kernel has no timer interrupt attribution per thread) and
//!   stays zero, as do the faults and block counts. `RUSAGE_CHILDREN` is zero
//!   because reaped children carry no accounting.
//! * `times` reports elapsed ticks since boot from the tick counter, and the
//!   user time in ticks converted from the same cycle counter `getrusage`
//!   reads, at `sysconf(_SC_CLK_TCK)` = 100 Hz.

use crate::{
    error,
    mm::user_access,
    syscall_handlers::{posix_timers, Context},
};
use core::mem::size_of;
use libc::{c_int, rlim_t};

/// The tick rate `sysconf(_SC_CLK_TCK)` reports and `times(2)` counts in.
const CLK_TCK: i64 = 100;

/// Nanoseconds in a second, for the tick conversion below.
const NS_PER_SEC: i64 = 1_000_000_000;

/// `struct rlimit64`: two LP64 words, no padding.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rlimit64 {
    cur: u64,
    hard: u64,
}

/// `struct timeval` on riscv64: two 64-bit words.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Timeval {
    tv_sec: i64,
    tv_usec: i64,
}

/// `struct rusage` on riscv64: two timevals followed by fourteen longs, 144
/// bytes in total. The fault, block, message and signal counters stay zero:
/// the kernel does not keep them, and a made-up number would be worse than
/// an honest zero.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rusage {
    ru_utime: Timeval,
    ru_stime: Timeval,
    ru_maxrss: i64,
    ru_ixrss: i64,
    ru_idrss: i64,
    ru_isrss: i64,
    ru_minflt: i64,
    ru_majflt: i64,
    ru_nswap: i64,
    ru_inblock: i64,
    ru_oublock: i64,
    ru_msgsnd: i64,
    ru_msgrcv: i64,
    ru_nsignals: i64,
    ru_nvcsw: i64,
    ru_nivcsw: i64,
}

/// `struct tms`: four `clock_t` counts at the reported tick rate.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Tms {
    tms_utime: i64,
    tms_stime: i64,
    tms_cutime: i64,
    tms_cstime: i64,
}

const RUSAGE_SELF: i32 = 0;
const RUSAGE_CHILDREN: i32 = -1;
const RUSAGE_THREAD: i32 = 1;

/// The Linux resource numbers the `RLIMIT_*` calls name. The limit table is
/// indexed by them and `prlimit64` passes them straight through.
fn resource_is_known(resource: i32) -> bool {
    resource >= 0
}

/// Split `ns` nanoseconds into `(seconds, microseconds)` for `struct timeval`.
pub(super) fn ns_to_timeval(ns: i64) -> Timeval {
    let ns = ns.max(0);
    Timeval {
        tv_sec: ns / NS_PER_SEC,
        tv_usec: (ns % NS_PER_SEC) / 1_000,
    }
}

/// Convert `ns` nanoseconds to `CLK_TCK` ticks, rounding down like the kernel
/// clock does. Kept separate so the arithmetic has a test that does not need
/// a running clock.
pub(super) fn ns_to_ticks(ns: i64) -> i64 {
    if ns <= 0 {
        return 0;
    }
    let ns_per_tick = NS_PER_SEC / CLK_TCK;
    ns / ns_per_tick
}

/// Stage `value`'s bytes into `ptr` in the caller's memory.
fn write_value<T>(ptr: usize, value: &T) -> isize {
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    // SAFETY: `value` is a live `T` and the view is exactly its bytes.
    let bytes =
        unsafe { core::slice::from_raw_parts(value as *const T as *const u8, size_of::<T>()) };
    match user_access::copy_to_user(root, ptr, bytes) {
        Ok(()) => 0,
        Err(e) => e.to_errno() as isize,
    }
}

/// Read `size_of::<T>()` bytes from `ptr` in the caller's memory.
fn read_value<T: Default>(ptr: usize) -> Result<T, isize> {
    let root = user_access::current_root().map_err(|e| e.to_errno() as isize)?;
    let mut value = T::default();
    // SAFETY: `value` is a live `T` and the view is exactly its bytes.
    let bytes =
        unsafe { core::slice::from_raw_parts_mut(&mut value as *mut T as *mut u8, size_of::<T>()) };
    user_access::copy_from_user(root, bytes, ptr).map_err(|e| e.to_errno() as isize)?;
    Ok(value)
}

/// `prlimit64(2)`.
pub fn do_prlimit64(pid: i32, resource: i32, new_limit: usize, old_limit: usize) -> isize {
    if !resource_is_known(resource) {
        return error::code::EINVAL.to_errno() as isize;
    }
    let target = if pid == 0 {
        match crate::process::current_process() {
            Some(p) => p,
            None => return error::code::ESRCH.to_errno() as isize,
        }
    } else if pid > 0 {
        match crate::process::process_by_pid(pid as u32) {
            Some(p) => p,
            None => return error::code::ESRCH.to_errno() as isize,
        }
    } else {
        return error::code::ESRCH.to_errno() as isize;
    };
    let old = target.limits().irqsave_read().get(resource);
    let Some((soft, hard)) = old else {
        return error::code::EINVAL.to_errno() as isize;
    };
    if new_limit != 0 {
        let requested = match read_value::<Rlimit64>(new_limit) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if requested.cur > requested.hard {
            return error::code::EINVAL.to_errno() as isize;
        }
        if let Err(errno) = target.limits().irqsave_write().set(
            resource,
            requested.cur as rlim_t,
            requested.hard as rlim_t,
        ) {
            return -(errno as isize);
        }
    }
    if old_limit != 0 {
        let pair = Rlimit64 {
            cur: soft as u64,
            hard: hard as u64,
        };
        let ret = write_value(old_limit, &pair);
        if ret != 0 {
            return ret;
        }
    }
    0
}

/// `getrusage(2)`.
pub fn do_getrusage(who: i32, usage: usize) -> isize {
    if !matches!(who, RUSAGE_SELF | RUSAGE_CHILDREN | RUSAGE_THREAD) {
        return error::code::EINVAL.to_errno() as isize;
    }
    if usage == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let user_ns = match who {
        RUSAGE_THREAD => posix_timers::current_thread_cpu_time_ns(),
        RUSAGE_SELF => posix_timers::current_process_cpu_time_ns(),
        // Reaped children keep no accounting.
        _ => 0,
    };
    let r = Rusage {
        ru_utime: ns_to_timeval(user_ns),
        ..Rusage::default()
    };
    write_value(usage, &r)
}

/// `times(2)`: elapsed `CLK_TCK` ticks since boot, and the calling process's
/// CPU time in `buf` when it is non-null.
pub fn do_times(buf: usize) -> isize {
    let elapsed = posix_timers::monotonic_time_ns();
    if buf != 0 {
        let user_ns = posix_timers::current_process_cpu_time_ns();
        let tms = Tms {
            tms_utime: ns_to_ticks(user_ns),
            ..Tms::default()
        };
        let ret = write_value(buf, &tms);
        if ret != 0 {
            return ret;
        }
    }
    ns_to_ticks(elapsed) as isize
}

pub(crate) mod sys_prlimit64 {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, pid, i32);
        map_args!(ctx.args, 1, resource, i32);
        map_args!(ctx.args, 2, new_limit, usize);
        map_args!(ctx.args, 3, old_limit, usize);
        super::do_prlimit64(pid, resource, new_limit, old_limit) as usize
    }
}

pub(crate) mod sys_getrusage {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, who, i32);
        map_args!(ctx.args, 1, usage, usize);
        super::do_getrusage(who, usage) as usize
    }
}

pub(crate) mod sys_times {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, buf, usize);
        super::do_times(buf) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's own harness, not the std one.
    use blueos_test_macro::test;

    #[test]
    fn the_layouts_are_the_linux_abi_ones() {
        assert_eq!(size_of::<Rlimit64>(), 16);
        assert_eq!(size_of::<Timeval>(), 16);
        // Two timevals plus fourteen longs, as glibc's riscv64 `struct rusage`.
        assert_eq!(size_of::<Rusage>(), 144);
        assert_eq!(size_of::<Tms>(), 32);
    }

    #[test]
    fn nanoseconds_become_timevals_and_ticks() {
        let tv = ns_to_timeval(1_234_567_890);
        assert_eq!((tv.tv_sec, tv.tv_usec), (1, 234_567));
        assert_eq!(ns_to_ticks(1_000_000_000), CLK_TCK);
        assert_eq!(ns_to_ticks(10_000_000), 1);
        assert_eq!(ns_to_ticks(0), 0);
        assert_eq!(ns_to_ticks(-5), 0);
    }

    #[test]
    fn bad_arguments_are_refused_before_any_memory_is_touched() {
        assert_eq!(do_getrusage(99, 0), error::code::EINVAL.to_errno() as isize);
        assert_eq!(
            do_getrusage(RUSAGE_SELF, 0),
            error::code::EFAULT.to_errno() as isize
        );
        assert_eq!(
            do_prlimit64(0, -1, 0, 0),
            error::code::EINVAL.to_errno() as isize
        );
        assert_eq!(
            do_prlimit64(999_999, 7, 0, 0),
            error::code::ESRCH.to_errno() as isize
        );
        assert_eq!(
            do_prlimit64(-1, 7, 0, 0),
            error::code::ESRCH.to_errno() as isize
        );
    }
}
