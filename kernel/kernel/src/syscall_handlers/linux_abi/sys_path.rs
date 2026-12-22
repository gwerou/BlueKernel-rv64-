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

//! `mkdirat(2)`, `unlinkat(2)`, `faccessat(2)` — the path-management half of
//! the file ABI.
//!
//! The kernel's own VFS has created, removed and tested paths for a while; what
//! was missing was the Linux translation. That gap is visible: a program running
//! on this ABI could open, read and write files but not create a directory,
//! delete a file, or ask whether a path exists, so `mkdir`, `rm` and `test -f`
//! were all unavailable to anything built for Linux.
//!
//! All three take `(dirfd, path, ...)`, so they share [`read_user_path`] — one
//! copy of the rule about which descriptors and which paths are accepted, which
//! is also what `openat` uses. Resolution is `AT_FDCWD` plus an absolute path
//! only: a relative path needs the process working directory, which is not
//! plumbed in yet, and answering the wrong path is worse than refusing.
//!
//! `faccessat` checks existence, not permissions. Every process on this kernel
//! runs as the same identity (`uid 0`, see [`super::sys_identity`]), so the
//! `R_OK`/`W_OK` bits cannot change the answer today; the call still has to
//! answer, because `test`, `[ -w ]` and configure scripts use it as the
//! existence probe.

use crate::{error, mm::user_access};

/// Resolve a relative path against this descriptor.
pub(super) const AT_FDCWD: i32 = -100;

/// `unlinkat` removes a directory instead of a file.
const AT_REMOVEDIR: i32 = 0x200;

/// Longest accepted path, terminator included.
///
/// Linux uses `PATH_MAX` (4096); a 256-byte cap keeps the buffer on the syscall
/// stack and still covers every path this kernel can mount today.
pub(super) const PATH_MAX: usize = 256;

/// `AT_FDCWD` and an absolute path are the only accepted combination.
///
/// # Errors
/// - [`crate::error::code::EINVAL`] — `dirfd` is not `AT_FDCWD`, the path is null or
///   relative, or the calling thread has no process.
/// - [`crate::error::code::EFAULT`] — the path leaves user-readable memory.
/// - [`crate::error::code::ENAMETOOLONG`] — no terminator within [`PATH_MAX`].
pub(super) fn read_user_path(dirfd: i32, path: usize) -> Result<([u8; PATH_MAX], usize), isize> {
    if dirfd != AT_FDCWD || path == 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return Err(e.to_errno() as isize),
    };
    let mut buffer = [0u8; PATH_MAX];
    let len = match user_access::copy_string_from_user(root, &mut buffer, path) {
        Ok(len) => len,
        Err(e) => return Err(e.to_errno() as isize),
    };
    if len == 0 || buffer[0] != b'/' {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    // `copy_string_from_user` never fills the buffer, so the terminator lands
    // inside it and the VFS can read the path as a C string.
    buffer[len] = 0;
    Ok((buffer, len))
}

/// `mkdirat(2)`: create one directory.
///
/// # Errors
/// As [`read_user_path`], plus `EEXIST` if the name is taken, `ENOSPC` if the
/// filesystem is full, and `EROFS`/`ENOTSUP` from a filesystem that cannot
/// create entries.
pub fn do_mkdirat(dirfd: i32, path: usize, mode: usize) -> isize {
    let (buffer, _len) = match read_user_path(dirfd, path) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    super::super::vfs_syscalls::mkdir(buffer.as_ptr() as *const libc::c_char, mode as libc::mode_t)
        as isize
}

/// `unlinkat(2)`: remove a name, or a directory when `AT_REMOVEDIR` is set.
///
/// The `AT_REMOVEDIR` split is the whole point of this call over `unlink`:
/// `rm -r` walks a tree and needs both under one number. Unknown flag bits are
/// refused rather than ignored, so a caller that passes a bit this kernel does
/// not implement learns that instead of getting a plausible but different
/// operation.
///
/// # Errors
/// As [`read_user_path`], plus `EISDIR` when a file is removed as a directory
/// (or the reverse), `ENOTEMPTY` for a non-empty directory, and `ENOENT`.
pub fn do_unlinkat(dirfd: i32, path: usize, flags: i32) -> isize {
    if flags & !AT_REMOVEDIR != 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    let (buffer, _len) = match read_user_path(dirfd, path) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    let path = buffer.as_ptr() as *const libc::c_char;
    if flags & AT_REMOVEDIR != 0 {
        super::super::vfs_syscalls::rmdir(path) as isize
    } else {
        super::super::vfs_syscalls::unlink(path) as isize
    }
}

/// `faccessat(2)`: does this path exist for this caller?
///
/// `F_OK` (0) asks for existence, and so does everything else here: with one
/// identity, `R_OK`/`W_OK`/`X_OK` can only ever agree with it. A path that does
/// not resolve is `ENOENT`; a directory component that is not a directory comes
/// back from the lookup as `ENOTDIR`, which is the answer `test -d` expects.
///
/// `flags` must be zero. `AT_EACCESS` (0x200) is the only flag Linux defines
/// here and it only changes which identity is used, which is a distinction this
/// kernel does not have yet.
///
/// # Errors
/// As [`read_user_path`], plus `ENOENT`/`ENOTDIR` from the lookup.
pub fn do_faccessat(dirfd: i32, path: usize, _mode: usize, flags: i32) -> isize {
    if flags != 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    let (buffer, len) = match read_user_path(dirfd, path) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    let Ok(path) = core::str::from_utf8(&buffer[..len]) else {
        return error::code::EINVAL.to_errno() as isize;
    };
    match super::super::vfs_syscalls::path_attr(path) {
        Some(_) => 0,
        None => error::code::ENOENT.to_errno() as isize,
    }
}

// One module per number: the dispatch table names the syscall, and a table
// entry resolves to `handle_context` inside the module of the same name.

pub(crate) mod sys_mkdirat {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, dirfd, i32);
        map_args!(ctx.args, 1, path, usize);
        map_args!(ctx.args, 2, mode, usize);
        super::do_mkdirat(dirfd, path, mode) as usize
    }
}

pub(crate) mod sys_unlinkat {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, dirfd, i32);
        map_args!(ctx.args, 1, path, usize);
        map_args!(ctx.args, 2, flags, i32);
        super::do_unlinkat(dirfd, path, flags) as usize
    }
}

pub(crate) mod sys_faccessat {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, dirfd, i32);
        map_args!(ctx.args, 1, path, usize);
        map_args!(ctx.args, 2, mode, usize);
        map_args!(ctx.args, 3, flags, i32);
        super::do_faccessat(dirfd, path, mode, flags) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's test image runs its own harness, so `#[test]` has to be
    // this attribute: the builtin one pulls libtest and std into a `#![no_std]`
    // crate and collides with its `panic_handler`.
    use blueos_test_macro::test;

    // The kernel's own unit tests run without a user process, so the resolver
    // rejects everything: these pin the argument checks that must not depend on
    // there being a caller.
    #[test]
    fn relative_paths_and_foreign_descriptors_are_refused() {
        assert_eq!(
            read_user_path(3, 0x1000),
            Err(error::code::EINVAL.to_errno() as isize)
        );
        assert_eq!(
            read_user_path(AT_FDCWD, 0),
            Err(error::code::EINVAL.to_errno() as isize)
        );
    }

    #[test]
    fn unlinkat_refuses_flags_it_does_not_implement() {
        // Checked before the path is read, so no caller is needed.
        assert_eq!(
            do_unlinkat(AT_FDCWD, 0x1000, 0x400),
            error::code::EINVAL.to_errno() as isize
        );
        assert_eq!(
            do_faccessat(AT_FDCWD, 0x1000, 0, 0x200),
            error::code::EINVAL.to_errno() as isize
        );
    }
}
