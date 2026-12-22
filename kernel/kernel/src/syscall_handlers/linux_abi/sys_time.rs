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

//! The time family: `clock_gettime`, `clock_getres`, `clock_nanosleep`,
//! `nanosleep` and `gettimeofday`.
//!
//! The kernel has had a working clock and an interruptible sleep for a long
//! time — the native table serves `clock_nanosleep` from
//! [`crate::syscall_handlers::posix_timers`], and the POSIX timers are built on
//! the same two counters. What the Linux table was missing is the *transport*:
//! its callers pass user pointers, and on RV64 the kernel runs in M-mode where
//! a `satp` translation does not apply, so the handler has to move the struct
//! through [`crate::mm::user_access`] and hand `posix_timers` a kernel copy.
//! That is exactly what this module adds; the arithmetic stays in one place.
//!
//! Clock ids are remapped rather than refused: a runtime that asks for
//! `CLOCK_MONOTONIC_RAW`, `CLOCK_BOOTTIME` or either of the coarse clocks gets
//! the closest counter this kernel has, which is what those ids promise —
//! raw and coarse differ in drift and resolution, not in rate.

use crate::{
    error,
    mm::user_access,
    syscall_handlers::{posix_timers, Context},
};
use core::mem::size_of;

/// Nanoseconds in a second, the unit every conversion here works in.
const NS_PER_SEC: i64 = 1_000_000_000;

// The asm-generic clock ids, as they arrive in `a0`.
const CLOCK_REALTIME: i32 = 0;
const CLOCK_MONOTONIC: i32 = 1;
const CLOCK_PROCESS_CPUTIME_ID: i32 = 2;
const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
const CLOCK_MONOTONIC_RAW: i32 = 4;
const CLOCK_REALTIME_COARSE: i32 = 5;
const CLOCK_MONOTONIC_COARSE: i32 = 6;
const CLOCK_BOOTTIME: i32 = 7;

/// The asm-generic LP64 `struct timespec`: two 64-bit fields, no padding.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LinuxTimespec {
    tv_sec: i64,
    tv_nsec: i64,
}

/// The same shape with microseconds, as `gettimeofday` wants it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LinuxTimeval {
    tv_sec: i64,
    tv_usec: i64,
}

impl LinuxTimespec {
    fn from_ns(total_ns: i64) -> Self {
        // Truncating division would send a negative remainder the wrong way;
        // timestamps are only clamped at zero here, never negative.
        let ns = total_ns.max(0);
        Self {
            tv_sec: ns / NS_PER_SEC,
            tv_nsec: ns % NS_PER_SEC,
        }
    }

    /// The struct as bytes, so the copy out works on an unaligned pointer.
    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `Self` is `repr(C)`, fully initialised, and the slice borrows
        // `self` for exactly its lifetime.
        unsafe { core::slice::from_raw_parts(self as *const Self as *const u8, size_of::<Self>()) }
    }
}

impl LinuxTimeval {
    fn from_ns(total_ns: i64) -> Self {
        let ns = total_ns.max(0);
        Self {
            tv_sec: ns / NS_PER_SEC,
            tv_usec: (ns % NS_PER_SEC) / 1_000,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        // SAFETY: as above.
        unsafe { core::slice::from_raw_parts(self as *const Self as *const u8, size_of::<Self>()) }
    }
}

/// Read a `struct timespec` from user memory.
///
/// The buffer is a local array, so the caller's pointer needs no alignment
/// beyond what the ABI promises for its own fields.
fn read_timespec(root: usize, ptr: usize) -> Result<LinuxTimespec, isize> {
    if ptr == 0 {
        return Err(error::code::EFAULT.to_errno() as isize);
    }
    let mut raw = [0u8; size_of::<LinuxTimespec>()];
    user_access::copy_from_user(root, &mut raw, ptr).map_err(|e| e.to_errno() as isize)?;
    let mut word = [0u8; 8];
    word.copy_from_slice(&raw[..8]);
    let tv_sec = i64::from_le_bytes(word);
    word.copy_from_slice(&raw[8..]);
    let tv_nsec = i64::from_le_bytes(word);
    Ok(LinuxTimespec { tv_sec, tv_nsec })
}

/// Reject a request the clock cannot represent.
///
/// A negative second or a nanosecond outside `[0, 1e9)` is a programming error
/// in the caller, and Linux answers `EINVAL` rather than saturating: a slept
/// `1e9` nanoseconds would otherwise silently mean a full second.
fn validate_request(ts: &LinuxTimespec) -> Result<(), isize> {
    if ts.tv_sec < 0 || !(0..NS_PER_SEC).contains(&ts.tv_nsec) {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    Ok(())
}

/// Map a Linux clock id onto a counter this kernel keeps.
fn kernel_clock(clockid: i32) -> Option<i32> {
    let mapped = match clockid {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => CLOCK_REALTIME,
        CLOCK_MONOTONIC | CLOCK_MONOTONIC_RAW | CLOCK_MONOTONIC_COARSE | CLOCK_BOOTTIME => {
            CLOCK_MONOTONIC
        }
        CLOCK_PROCESS_CPUTIME_ID => CLOCK_PROCESS_CPUTIME_ID,
        CLOCK_THREAD_CPUTIME_ID => CLOCK_THREAD_CPUTIME_ID,
        _ => return None,
    };
    Some(mapped)
}

fn to_kernel(ts: LinuxTimespec) -> libc::timespec {
    libc::timespec {
        tv_sec: ts.tv_sec as libc::time_t,
        tv_nsec: ts.tv_nsec as libc::c_long,
    }
}

fn from_kernel(ts: libc::timespec) -> LinuxTimespec {
    LinuxTimespec {
        tv_sec: ts.tv_sec as i64,
        tv_nsec: ts.tv_nsec as i64,
    }
}

/// `clock_gettime(2)`.
///
/// # Errors
/// - `EINVAL` — unknown clock id.
/// - `EFAULT` — the result pointer is null or leaves user memory.
pub fn do_clock_gettime(clockid: i32, tp: usize) -> isize {
    let Some(kernel_id) = kernel_clock(clockid) else {
        return error::code::EINVAL.to_errno() as isize;
    };
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut local = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = posix_timers::clock_gettime(kernel_id as libc::clockid_t, &mut local);
    if ret != 0 {
        return ret as isize;
    }
    match user_access::copy_to_user(root, tp, from_kernel(local).as_bytes()) {
        Ok(()) => 0,
        Err(e) => e.to_errno() as isize,
    }
}

/// `clock_getres(2)`.
///
/// The resolution is one scheduler tick, which is the granularity a sleep can
/// actually round to; `tp` may be null, in which case the call only validates
/// the id.
pub fn do_clock_getres(clockid: i32, tp: usize) -> isize {
    if kernel_clock(clockid).is_none() {
        return error::code::EINVAL.to_errno() as isize;
    }
    if tp == 0 {
        return 0;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let ticks = blueos_kconfig::CONFIG_TICKS_PER_SECOND as i64;
    // At least a nanosecond: a clock is never infinitely fine, and a zero
    // resolution would make a caller's "spin until it moves" loop plausible.
    let res_ns = if ticks > 0 { NS_PER_SEC / ticks } else { 1 };
    // At least a nanosecond: a clock is never infinitely fine, and a zero
    // resolution would make a caller's "spin until it moves" loop plausible.
    let res_ns = res_ns.max(1);
    let res = LinuxTimespec {
        tv_sec: res_ns / NS_PER_SEC,
        tv_nsec: res_ns % NS_PER_SEC,
    };
    match user_access::copy_to_user(root, tp, res.as_bytes()) {
        Ok(()) => 0,
        Err(e) => e.to_errno() as isize,
    }
}

/// `gettimeofday(2)`.
///
/// The timezone argument is accepted and ignored, which is what Linux has done
/// since the field stopped carrying information; a caller that passes one is
/// not making a mistake.
pub fn do_gettimeofday(tv: usize, _tz: usize) -> isize {
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let value = LinuxTimeval::from_ns(posix_timers::realtime_time_ns());
    match user_access::copy_to_user(root, tv, value.as_bytes()) {
        Ok(()) => 0,
        Err(e) => e.to_errno() as isize,
    }
}

/// Shared body of `nanosleep` and `clock_nanosleep`.
///
/// `posix_timers::clock_nanosleep` already owns the loop — deadline pinned per
/// clock, wake on signal, remaining time reported back — so the only work here
/// is staging: read the request into a kernel copy, sleep, and copy the
/// remainder back out when the sleep was interrupted.
fn sleep(clockid: i32, flags: i32, request: usize, remaining: usize) -> isize {
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let requested = match read_timespec(root, request) {
        Ok(ts) => ts,
        Err(errno) => return errno,
    };
    if let Err(errno) = validate_request(&requested) {
        return errno;
    }
    let mut rem = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = posix_timers::clock_nanosleep(
        clockid as libc::clockid_t,
        flags,
        &to_kernel(requested),
        &mut rem,
    );
    if ret == -(libc::EINTR as libc::c_long) && remaining != 0 {
        // Only an interrupted sleep has a remainder to report; on success Linux
        // leaves the argument untouched, so writing zeros there would be a lie.
        if let Err(e) = user_access::copy_to_user(root, remaining, from_kernel(rem).as_bytes()) {
            return e.to_errno() as isize;
        }
    }
    ret as isize
}

/// `nanosleep(2)`: a relative sleep on the monotonic clock.
///
/// Monotonic rather than realtime because the request is a duration, and a
/// caller that set the wall clock backwards must not sleep for a day.
pub fn do_nanosleep(request: usize, remaining: usize) -> isize {
    sleep(CLOCK_MONOTONIC, 0, request, remaining)
}

/// `clock_nanosleep(2)`.
///
/// Error numbers come back in the return value rather than through `errno`,
/// which is the one place this call differs from the rest of the family.
pub fn do_clock_nanosleep(clockid: i32, flags: i32, request: usize, remaining: usize) -> isize {
    let Some(kernel_id) = kernel_clock(clockid) else {
        return error::code::EINVAL.to_errno() as isize;
    };
    // The sleep only supports the two running clocks; a CPU-time id would ask
    // for "sleep until this thread has used 10ms", which no kernel implements.
    if !matches!(kernel_id, CLOCK_REALTIME | CLOCK_MONOTONIC) {
        return error::code::EINVAL.to_errno() as isize;
    }
    sleep(kernel_id, flags, request, remaining)
}

pub(crate) mod sys_clock_gettime {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, clockid, i32);
        map_args!(ctx.args, 1, tp, usize);
        super::do_clock_gettime(clockid, tp) as usize
    }
}

pub(crate) mod sys_clock_getres {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, clockid, i32);
        map_args!(ctx.args, 1, tp, usize);
        super::do_clock_getres(clockid, tp) as usize
    }
}

pub(crate) mod sys_gettimeofday {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, tv, usize);
        map_args!(ctx.args, 1, tz, usize);
        super::do_gettimeofday(tv, tz) as usize
    }
}

pub(crate) mod sys_nanosleep {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, request, usize);
        map_args!(ctx.args, 1, remaining, usize);
        super::do_nanosleep(request, remaining) as usize
    }
}

pub(crate) mod sys_clock_nanosleep {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, clockid, i32);
        map_args!(ctx.args, 1, flags, i32);
        map_args!(ctx.args, 2, request, usize);
        map_args!(ctx.args, 3, remaining, usize);
        super::do_clock_nanosleep(clockid, flags, request, remaining) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;
    use core::ptr::addr_of;

    /// The two field layout is the ABI: a caller reads 8 bytes at a time from
    /// offset 0 and 8, and a struct with padding would still be 16 bytes but
    /// with the wrong second field.
    #[test]
    fn layouts_are_two_lp64_words() {
        let ts = LinuxTimespec::default();
        let base = addr_of!(ts) as usize;
        assert_eq!(size_of::<LinuxTimespec>(), 16);
        assert_eq!(addr_of!(ts.tv_nsec) as usize - base, 8);
        let tv = LinuxTimeval::default();
        let base = addr_of!(tv) as usize;
        assert_eq!(size_of::<LinuxTimeval>(), 16);
        assert_eq!(addr_of!(tv.tv_usec) as usize - base, 8);
    }

    /// Seconds and nanoseconds never leak into each other, including at the
    /// boundary where a remainder would carry.
    #[test]
    fn nanoseconds_split_into_seconds_and_remainder() {
        assert_eq!(LinuxTimespec::from_ns(0).tv_nsec, 0);
        assert_eq!(LinuxTimespec::from_ns(NS_PER_SEC - 1).tv_sec, 0);
        assert_eq!(LinuxTimespec::from_ns(NS_PER_SEC - 1).tv_nsec, 999_999_999);
        assert_eq!(LinuxTimespec::from_ns(NS_PER_SEC).tv_sec, 1);
        assert_eq!(LinuxTimespec::from_ns(5 * NS_PER_SEC + 250).tv_nsec, 250);
        // A negative instant (a clock that went backwards) clamps instead of
        // producing a negative nanoseconds field the caller would reject.
        assert_eq!(LinuxTimespec::from_ns(-1).tv_sec, 0);
        assert_eq!(LinuxTimeval::from_ns(1_500).tv_usec, 1);
        assert_eq!(LinuxTimeval::from_ns(999_999).tv_usec, 999);
    }

    /// A request that cannot be represented is an error, not a rounded sleep.
    #[test]
    fn invalid_requests_are_refused() {
        assert!(validate_request(&LinuxTimespec {
            tv_sec: 1,
            tv_nsec: 0
        })
        .is_ok());
        assert!(validate_request(&LinuxTimespec {
            tv_sec: -1,
            tv_nsec: 0
        })
        .is_err());
        assert!(validate_request(&LinuxTimespec {
            tv_sec: 0,
            tv_nsec: -1
        })
        .is_err());
        assert!(validate_request(&LinuxTimespec {
            tv_sec: 0,
            tv_nsec: NS_PER_SEC
        })
        .is_err());
    }

    /// Every id a caller may reasonably ask for maps somewhere; anything else
    /// is refused rather than silently answered with the monotonic clock.
    #[test]
    fn clock_ids_map_or_fail() {
        assert_eq!(kernel_clock(CLOCK_REALTIME), Some(CLOCK_REALTIME));
        assert_eq!(kernel_clock(CLOCK_BOOTTIME), Some(CLOCK_MONOTONIC));
        assert_eq!(kernel_clock(CLOCK_MONOTONIC_RAW), Some(CLOCK_MONOTONIC));
        assert_eq!(kernel_clock(CLOCK_REALTIME_COARSE), Some(CLOCK_REALTIME));
        assert_eq!(kernel_clock(CLOCK_MONOTONIC_COARSE), Some(CLOCK_MONOTONIC));
        assert_eq!(
            kernel_clock(CLOCK_THREAD_CPUTIME_ID),
            Some(CLOCK_THREAD_CPUTIME_ID)
        );
        assert_eq!(kernel_clock(8), None);
        assert_eq!(kernel_clock(-1), None);
    }
}
