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

//! Shared poll(2) syscall marshalling for the C ABI wrapper in librs and the
//! newlib adapter crate. The caller supplies the C-facing errno policy.

use blueos_header::{syscalls::NR::Poll, PollFd};
#[cfg(not(syscall_mode = "linux_abi"))]
use blueos_scal::bk_syscall;
#[cfg(syscall_mode = "linux_abi")]
use blueos_scal::{bk_syscall, LinuxSysno};
use libc::{c_int, c_void, nfds_t};

pub const MAX_NFDS: usize = 64;

/// Poll a C `struct pollfd` array (newlib layout: `int fd; short events;
/// short revents;`, 8 bytes per entry). Returns the kernel's ready count or
/// a positive errno.
pub unsafe fn poll_raw(fds: *mut c_void, nfds: nfds_t, timeout: c_int) -> Result<c_int, c_int> {
    if fds.is_null() || nfds as usize > MAX_NFDS {
        return Err(libc::EINVAL);
    }
    let count = nfds as usize;
    let mut staged = [PollFd::default(); MAX_NFDS];
    for (i, slot) in staged[..count].iter_mut().enumerate() {
        unsafe {
            let base = (fds as *const u8).add(i * core::mem::size_of::<PollFd>());
            slot.fd = core::ptr::read_unaligned(base as *const c_int);
            slot.events = core::ptr::read_unaligned(base.add(4) as *const i16);
        }
        slot.revents = 0;
    }
    #[cfg(syscall_mode = "linux_abi")]
    let ret = {
        // Linux has no `poll` on rv64; `ppoll` takes an absolute-free
        // `timespec` timeout (null = wait forever) and an optional sigmask.
        let ts = libc::timespec {
            tv_sec: (timeout / 1000) as _,
            tv_nsec: ((timeout % 1000) as libc::c_long) * 1_000_000,
        };
        let ts_ptr: *const libc::timespec = if timeout < 0 { core::ptr::null() } else { &ts };
        unsafe {
            bk_syscall!(
                LinuxSysno::Ppoll as usize,
                staged.as_mut_ptr(),
                count,
                ts_ptr,
                0usize,
                0usize
            ) as c_int
        }
    };
    #[cfg(not(syscall_mode = "linux_abi"))]
    let ret = bk_syscall!(Poll, staged.as_mut_ptr(), count, timeout) as c_int;
    if ret < 0 {
        return Err(-ret);
    }
    for (i, slot) in staged[..count].iter().enumerate() {
        unsafe {
            let base = (fds as *mut u8).add(i * core::mem::size_of::<PollFd>());
            core::ptr::write_unaligned(base.add(6) as *mut i16, slot.revents);
        }
    }
    Ok(ret)
}
