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

//! `write(2)` — copy caller bytes into a device or file.
//!
//! The mirror image of [`super::sys_read`]: RV64 runs in machine mode with the
//! kernel identity-mapped, so the caller's pointer cannot be handed to the
//! driver. The bytes are staged into a kernel buffer first.
//!
//! A short write past the stage buffer is reported as such — that is legal for
//! `write(2)` — rather than looping, because a device that blocks mid-write
//! would otherwise hold the syscall across several yields.

use crate::{error, mm::user_access, syscall_handlers::Context};

/// Bytes staged per call.
const WRITE_MAX: usize = 256;

/// # Errors
/// - [`error::code::EINVAL`] — the buffer pointer is null, or the calling
///   thread has no process.
/// - [`error::code::EFAULT`] — the source leaves user-readable memory.
/// - Whatever the VFS or the driver reports.
pub fn do_write(fd: i32, buf: usize, count: usize) -> isize {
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
    let mut stage = [0u8; WRITE_MAX];
    let chunk = count.min(WRITE_MAX);
    if let Err(e) = user_access::copy_from_user(root, &mut stage[..chunk], buf) {
        return e.to_errno() as isize;
    }
    super::super::vfs_syscalls::write_into(fd, &stage[..chunk])
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, fd, i32);
    map_args!(ctx.args, 1, buf, usize);
    map_args!(ctx.args, 2, count, usize);
    do_write(fd, buf, count) as usize
}
