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

//! `read(2)` — copy device or file bytes into a caller buffer.
//!
//! The native table hands the caller's pointer straight to the driver, which is
//! only sound where a user address is also a kernel address. RV64 runs in
//! machine mode with the kernel identity-mapped and the user `satp` swapped in
//! only while user code runs, so this entry has to stage: read into a kernel
//! buffer and copy the result out through the page walk.
//!
//! The stage buffer is deliberately small and lives on the syscall stack, the
//! same way `sys_openat` stages a path. A descriptor that blocks (`/dev/inputN`
//! waits for an event) therefore always has room for its first record.

use crate::{error, mm::user_access, syscall_handlers::Context};

/// Bytes staged per call. Linux would read straight into user memory; the copy
/// here is what makes the read legal, and one page per call is enough for an
/// interactive shell and cheap enough not to grow the syscall stack.
const READ_MAX: usize = 256;

/// # Errors
/// - [`error::code::EINVAL`] — `count` overflows the stage buffer's rounding, or
///   the calling thread has no process.
/// - [`error::code::EFAULT`] — the destination leaves user-writable memory.
/// - Whatever the VFS or the driver reports.
pub fn do_read(fd: i32, buf: usize, count: usize) -> isize {
    if buf == 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    if count == 0 {
        return 0;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut stage = [0u8; READ_MAX];
    let want = count.min(READ_MAX);
    let got = super::super::vfs_syscalls::read_into(fd, &mut stage[..want]);
    if got < 0 {
        return got;
    }
    let got = got as usize;
    if got == 0 {
        return 0;
    }
    match user_access::copy_to_user(root, buf, &stage[..got]) {
        Ok(()) => got as isize,
        Err(e) => e.to_errno() as isize,
    }
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, fd, i32);
    map_args!(ctx.args, 1, buf, usize);
    map_args!(ctx.args, 2, count, usize);
    do_read(fd, buf, count) as usize
}
