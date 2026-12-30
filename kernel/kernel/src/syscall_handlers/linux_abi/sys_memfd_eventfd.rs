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

//! `memfd_create(2)` and `eventfd2(2)` on the Linux ABI.
//!
//! Both objects already exist in the VFS: the memfd is the shared anonymous
//! run a Wayland client hands over a socket, and the eventfd is the counter a
//! poll loop waits on. Their Linux shapes match the native ones except the
//! syscall numbers (`memfd_create` 279, `eventfd2` 290). The memfd name is
//! only validated for non-null (this kernel has no `/proc` to show it in), so
//! the raw user pointer needs no staging.

use crate::syscall_handlers::Context;

/// `memfd_create(name, flags)`.
pub fn do_memfd_create(name: usize, flags: i32) -> isize {
    if name == 0 {
        return -libc::EFAULT as isize;
    }
    crate::vfs::memfd::memfd_create(name as *const libc::c_char, flags) as isize
}

/// `eventfd2(init, flags)`.
pub fn do_eventfd2(init: u32, flags: i32) -> isize {
    match crate::vfs::eventfd::eventfd(init, flags) {
        Ok(fd) => fd as isize,
        Err(err) => err.to_errno() as isize,
    }
}

pub(crate) mod sys_memfd_create {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, name, usize);
        map_args!(ctx.args, 1, flags, i32);
        super::do_memfd_create(name, flags) as usize
    }
}

pub(crate) mod sys_eventfd2 {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, init, u32);
        map_args!(ctx.args, 1, flags, i32);
        super::do_eventfd2(init, flags) as usize
    }
}
