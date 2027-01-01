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

//! C entry points for `epoll`: create an instance, manage its watch list and
//! wait for readiness. Only the Linux ABI table carries these numbers; other
//! builds answer `ENOSYS`.

use libc::{c_int, c_void};

#[cfg(syscall_mode = "linux_abi")]
use blueos_scal::{bk_syscall, LinuxSysno};

#[cfg(syscall_mode = "linux_abi")]
fn ret_to_c(ret: isize) -> c_int {
    if ret < 0 {
        crate::errno::ERRNO.set((-ret) as i32);
        -1
    } else {
        ret as c_int
    }
}

#[cfg(not(syscall_mode = "linux_abi"))]
fn ret_to_c(_ret: isize) -> c_int {
    crate::errno::ERRNO.set(libc::ENOSYS);
    -1
}

/// `int epoll_create1(int flags)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn epoll_create1(flags: c_int) -> c_int {
    #[cfg(syscall_mode = "linux_abi")]
    let ret = unsafe { bk_syscall!(LinuxSysno::EpollCreate1 as usize, flags) } as isize;
    #[cfg(not(syscall_mode = "linux_abi"))]
    let ret: isize = 0;
    ret_to_c(ret)
}

/// `int epoll_ctl(int epfd, int op, int fd, struct epoll_event *event)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn epoll_ctl(epfd: c_int, op: c_int, fd: c_int, event: *mut c_void) -> c_int {
    #[cfg(syscall_mode = "linux_abi")]
    let ret = unsafe { bk_syscall!(LinuxSysno::EpollCtl as usize, epfd, op, fd, event,) } as isize;
    #[cfg(not(syscall_mode = "linux_abi"))]
    let ret: isize = 0;
    ret_to_c(ret)
}

/// `int epoll_pwait(int epfd, struct epoll_event *events, int maxevents,
/// int timeout, const sigset_t *sigmask)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn epoll_pwait(
    epfd: c_int,
    events: *mut c_void,
    maxevents: c_int,
    timeout: c_int,
    sigmask: *const c_void,
) -> c_int {
    #[cfg(syscall_mode = "linux_abi")]
    let ret = unsafe {
        bk_syscall!(
            LinuxSysno::EpollPwait as usize,
            epfd,
            events,
            maxevents,
            timeout,
            sigmask,
            core::mem::size_of::<u64>(),
        )
    } as isize;
    #[cfg(not(syscall_mode = "linux_abi"))]
    let ret: isize = 0;
    ret_to_c(ret)
}

/// `int epoll_wait(int epfd, struct epoll_event *events, int maxevents,
/// int timeout)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn epoll_wait(
    epfd: c_int,
    events: *mut c_void,
    maxevents: c_int,
    timeout: c_int,
) -> c_int {
    unsafe { epoll_pwait(epfd, events, maxevents, timeout, core::ptr::null()) }
}
