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

//! `epoll_create1(2)`, `epoll_ctl(2)` and `epoll_pwait(2)` on the Linux table.
//!
//! The epoll object lives in [`crate::vfs::epoll`]; this module is the ABI
//! translation. `epoll_ctl` stages the caller's `struct epoll_event` through
//! `user_access`, and `epoll_pwait` stages the returned event array, so the
//! VFS never dereferences a user pointer.
//!
//! `epoll_pwait`'s signal mask is validated for size and otherwise ignored,
//! matching `ppoll`: swapping the mask for the duration of the wait is not
//! implemented yet, and a non-null mask of the wrong size is `EINVAL`.

use crate::{
    error,
    mm::user_access,
    syscall_handlers::Context,
    vfs::epoll::{EpollEvent, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD, EPOLL_MAX_WATCHES},
};
use alloc::vec;

/// `epoll_create1(flags)`.
pub fn do_epoll_create1(flags: i32) -> isize {
    match crate::vfs::epoll::epoll_create1(flags) {
        Ok(fd) => fd as isize,
        Err(err) => err.to_errno() as isize,
    }
}

/// `epoll_ctl(epfd, op, fd, event)`.
pub fn do_epoll_ctl(epfd: i32, op: i32, fd: i32, event: usize) -> isize {
    let event = if op == EPOLL_CTL_ADD || op == EPOLL_CTL_MOD {
        if event == 0 {
            return error::code::EFAULT.to_errno() as isize;
        }
        let root = match user_access::current_root() {
            Ok(root) => root,
            Err(err) => return err.to_errno() as isize,
        };
        let mut staged = EpollEvent::default();
        // SAFETY: `staged` is a live `EpollEvent`; the byte view is its bytes.
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(
                &mut staged as *mut EpollEvent as *mut u8,
                core::mem::size_of::<EpollEvent>(),
            )
        };
        if let Err(err) = user_access::copy_from_user(root, bytes, event) {
            return err.to_errno() as isize;
        }
        Some(staged)
    } else if op == EPOLL_CTL_DEL {
        None
    } else {
        return error::code::EINVAL.to_errno() as isize;
    };
    match crate::vfs::epoll::epoll_ctl(epfd, op, fd, event) {
        Ok(()) => 0,
        Err(err) => err.to_errno() as isize,
    }
}

/// `epoll_pwait(epfd, events, maxevents, timeout, sigmask, sigsetsize)`.
pub fn do_epoll_pwait(
    epfd: i32,
    events: usize,
    maxevents: i32,
    timeout: i32,
    sigmask: usize,
    sigsetsize: usize,
) -> isize {
    if sigmask != 0 && sigsetsize != core::mem::size_of::<u64>() {
        return error::code::EINVAL.to_errno() as isize;
    }
    if maxevents <= 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    if events == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(err) => return err.to_errno() as isize,
    };
    // Never wait for more events than the epoll object can hold; a larger
    // caller buffer is fine, only the ready prefix is written.
    let want = (maxevents as usize).min(EPOLL_MAX_WATCHES);
    let mut out = vec![EpollEvent::default(); want];
    let ready = match crate::vfs::epoll::epoll_wait(epfd, &mut out, timeout) {
        Ok(count) => count,
        Err(err) => return err.to_errno() as isize,
    };
    if ready > 0 {
        // SAFETY: `ready <= out.len()`, and the slice is a byte view of the
        // initialized events to copy out.
        let bytes = unsafe {
            core::slice::from_raw_parts(
                out.as_ptr() as *const u8,
                ready * core::mem::size_of::<EpollEvent>(),
            )
        };
        if let Err(err) = user_access::copy_to_user(root, events, bytes) {
            return err.to_errno() as isize;
        }
    }
    ready as isize
}

pub(crate) mod sys_epoll_create1 {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, flags, i32);
        super::do_epoll_create1(flags) as usize
    }
}

pub(crate) mod sys_epoll_ctl {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, epfd, i32);
        map_args!(ctx.args, 1, op, i32);
        map_args!(ctx.args, 2, fd, i32);
        map_args!(ctx.args, 3, event, usize);
        super::do_epoll_ctl(epfd, op, fd, event) as usize
    }
}

pub(crate) mod sys_epoll_pwait {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, epfd, i32);
        map_args!(ctx.args, 1, events, usize);
        map_args!(ctx.args, 2, maxevents, i32);
        map_args!(ctx.args, 3, timeout, i32);
        map_args!(ctx.args, 4, sigmask, usize);
        map_args!(ctx.args, 5, sigsetsize, usize);
        super::do_epoll_pwait(epfd, events, maxevents, timeout, sigmask, sigsetsize) as usize
    }
}
