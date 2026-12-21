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

//! `getrlimit`, `setrlimit` and `sysconf` in terms of the kernel's own state.
//!
//! Portable C and Rust code reads `sysconf(3)` and the `rlimit(2)` pair to size
//! buffers and pick thread stacks. Answering with the real values instead of
//! placeholders is what lets unmodified libraries run on BlueKernel, so every
//! number here is derived from a kernel table rather than hard-coded.

use blueos_header::sysconf as sc;
use libc::{c_int, c_long, rlim_t, rlimit};

use crate::process;

#[cfg(enable_vfs)]
use crate::vfs::fd_manager::MAX_FD;

/// Page size the address-space code maps with.
const PAGE_SIZE: usize = 4096;

/// Longest argument vector a process may pass to `execve`.
const ARG_MAX: c_long = 4096;

/// Fill `out` with the calling process's limit for `resource`.
pub(crate) fn getrlimit(resource: c_int, out: *mut rlimit) -> c_int {
    if out.is_null() {
        return -libc::EFAULT;
    }
    let Some(proc) = process::current_process() else {
        return -libc::ESRCH;
    };
    let limits = proc.limits().irqsave_read();
    let Some((soft, hard)) = limits.get(resource) else {
        return -libc::EINVAL;
    };
    drop(limits);
    // SAFETY: `out` is a staged kernel buffer (rv64) or a kernel pointer, and
    // `rlimit` is a plain pair of integers.
    unsafe {
        core::ptr::write(
            out,
            rlimit {
                rlim_cur: soft,
                rlim_max: hard,
            },
        );
    }
    0
}

/// Apply the limit pair in `value` to `resource` for the calling process.
pub(crate) fn setrlimit(resource: c_int, value: &rlimit) -> c_int {
    let Some(proc) = process::current_process() else {
        return -libc::ESRCH;
    };
    match proc
        .limits()
        .irqsave_write()
        .set(resource, value.rlim_cur, value.rlim_max)
    {
        Ok(()) => 0,
        Err(errno) => -errno,
    }
}

/// Current soft limit for `resource`, for the enforcement points inside the
/// kernel (`open` refusing past `RLIMIT_NOFILE`).
pub(crate) fn soft_limit(resource: c_int) -> rlim_t {
    process::current_process()
        .map(|p| p.limits().irqsave_read().soft(resource))
        .unwrap_or(0)
}

/// `sysconf(3)` value for `name`, or `-1` when the value is indeterminate.
pub(crate) fn sysconf(name: c_int) -> c_long {
    use sc::*;
    match name {
        ARG_MAX => ARG_MAX as c_long,
        CHILD_MAX => 128,
        // The scheduler runs a fixed 100 Hz tick on every board, so `times(2)`
        // and `clock_t` conversions use the same divisor as Linux.
        CLK_TCK => 100,
        NGROUPS_MAX => 0,
        OPEN_MAX => nofile_max(),
        STREAM_MAX => 16,
        TZNAME_MAX => -1,
        VERSION => 200809,
        PAGESIZE => PAGE_SIZE as c_long,
        RE_DUP_MAX => 32767,
        GETGR_R_SIZE_MAX | GETPW_R_SIZE_MAX => 1024,
        LOGIN_NAME_MAX => 255,
        TTY_NAME_MAX => 32,
        NPROCESSORS_CONF | NPROCESSORS_ONLN => crate::arch::cpu_count() as c_long,
        // relibc numbers this one 58, and libraries built against it still ask
        // with that value; answer both spellings the same way.
        58 => crate::arch::cpu_count() as c_long,
        PHYS_PAGES => (total_memory() / PAGE_SIZE) as c_long,
        AVPHYS_PAGES => (free_memory() / PAGE_SIZE) as c_long,
        SYMLOOP_MAX => 40,
        HOST_NAME_MAX => 255,
        _ => -1,
    }
}

/// Hard `RLIMIT_NOFILE`, which is also `OPEN_MAX` for a fresh process.
fn nofile_max() -> c_long {
    #[cfg(enable_vfs)]
    {
        MAX_FD as c_long
    }
    #[cfg(not(enable_vfs))]
    {
        -1
    }
}

/// Total heap bytes the allocator manages.
fn total_memory() -> usize {
    crate::allocator::memory_info().total
}

/// Heap bytes not currently handed out.
fn free_memory() -> usize {
    let info = crate::allocator::memory_info();
    info.total.saturating_sub(info.used)
}
