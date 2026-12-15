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

//! `openat(2)` — turn a user path into a per-process descriptor.
//!
//! The path arrives as a user pointer, which RV64 cannot dereference directly;
//! [`user_access::copy_string_from_user`] walks it through the process root
//! table into a stack buffer first. What is left is the VFS open that the
//! native ABI already uses, so both tables end up at the same inode.
//!
//! Only `AT_FDCWD` with an absolute path is accepted. A relative path needs
//! either a directory descriptor or the process working directory, and neither
//! is plumbed to this entry point yet — rejecting is better than resolving
//! against an address the caller did not ask for.

use crate::{error, mm::user_access, syscall_handlers::Context};

/// `openat` resolves a relative path against this descriptor.
const AT_FDCWD: i32 = -100;

/// Longest accepted path, terminator included.
///
/// Linux uses `PATH_MAX` (4096); a 256-byte cap keeps the buffer on the syscall
/// stack and still covers every path this kernel can mount today.
const PATH_MAX: usize = 256;

/// # Errors
/// - [`error::code::EINVAL`] — `dirfd` is not `AT_FDCWD`, the path is null or
///   relative, or the calling thread has no process.
/// - [`error::code::EFAULT`] — the path leaves user-readable memory.
/// - [`error::code::ENAMETOOLONG`] — no terminator within [`PATH_MAX`].
/// - Whatever the VFS reports for the lookup.
pub fn do_openat(dirfd: i32, path: usize, flags: usize, mode: usize) -> isize {
    if dirfd != AT_FDCWD || path == 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut buffer = [0u8; PATH_MAX];
    let len = match user_access::copy_string_from_user(root, &mut buffer, path) {
        Ok(len) => len,
        Err(e) => return e.to_errno() as isize,
    };
    if len == 0 || buffer[0] != b'/' {
        return error::code::EINVAL.to_errno() as isize;
    }
    // `copy_string_from_user` never fills the buffer, so the terminator lands
    // inside it and the VFS can read the path as a C string.
    buffer[len] = 0;
    super::super::vfs_syscalls::open(
        buffer.as_ptr() as *const libc::c_char,
        flags as libc::c_int,
        mode as libc::mode_t,
    ) as isize
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, dirfd, i32);
    map_args!(ctx.args, 1, path, usize);
    map_args!(ctx.args, 2, flags, usize);
    map_args!(ctx.args, 3, mode, usize);
    do_openat(dirfd, path, flags, mode) as usize
}
