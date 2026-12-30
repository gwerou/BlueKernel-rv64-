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

//! `getrlimit(2)` / `setrlimit(2)` entry points.

use crate::errno::ERRNO;
#[cfg(not(syscall_mode = "linux_abi"))]
use blueos_header::syscalls::NR::{GetRlimit, SetRlimit};
use blueos_scal::bk_syscall;
#[cfg(syscall_mode = "linux_abi")]
use blueos_scal::LinuxSysno;
use libc::{c_int, rlimit};

/// See <https://pubs.opengroup.org/onlinepubs/9799919799/functions/getrlimit.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getrlimit(resource: c_int, rlim: *mut rlimit) -> c_int {
    if rlim.is_null() {
        ERRNO.set(libc::EFAULT);
        return -1;
    }
    // `prlimit64(0, resource, NULL, old)` reads the calling process's limit.
    #[cfg(syscall_mode = "linux_abi")]
    let ret = unsafe {
        bk_syscall!(
            LinuxSysno::Prlimit64 as usize,
            0 as c_int,
            resource,
            0usize,
            rlim
        )
    } as c_int;
    #[cfg(not(syscall_mode = "linux_abi"))]
    let ret = unsafe { bk_syscall!(GetRlimit, resource, rlim) } as c_int;
    if ret < 0 {
        ERRNO.set(-ret);
        return -1;
    }
    0
}

/// See <https://pubs.opengroup.org/onlinepubs/9799919799/functions/setrlimit.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn setrlimit(resource: c_int, rlim: *const rlimit) -> c_int {
    if rlim.is_null() {
        ERRNO.set(libc::EFAULT);
        return -1;
    }
    // `prlimit64(0, resource, new, NULL)` sets the calling process's limit.
    #[cfg(syscall_mode = "linux_abi")]
    let ret = unsafe {
        bk_syscall!(
            LinuxSysno::Prlimit64 as usize,
            0 as c_int,
            resource,
            rlim,
            0usize
        )
    } as c_int;
    #[cfg(not(syscall_mode = "linux_abi"))]
    let ret = unsafe { bk_syscall!(SetRlimit, resource, rlim) } as c_int;
    if ret < 0 {
        ERRNO.set(-ret);
        return -1;
    }
    0
}
