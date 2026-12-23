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

//! `chdir(2)`, `fchdir(2)`, `getcwd(2)` — the working directory, from the
//! Linux side.
//!
//! The VFS has had a working directory for a while (`vfs::path`'s
//! `get_working_dir`/`set_working_dir`, which `open` already resolves relative
//! paths against), but nothing in the Linux table could read or move it. A
//! program built for this ABI therefore could not `cd`, could not ask where it
//! was, and — because `openat` refused every relative path with `EINVAL` —
//! could not open a file by a relative name either. This module is the missing
//! half of that story; the path-reading half is `sys_path::read_user_path`.
//!
//! Two details of the ABI are easy to get wrong and are pinned here:
//!
//! * `getcwd` returns the length **including** the NUL, not the length of the
//!   string, and answers `ERANGE` — not a truncated path — when the caller's
//!   buffer is one byte too small.
//! * `fchdir` takes a *directory* descriptor. A descriptor for a regular file
//!   is `ENOTDIR`, because a working directory that is a file breaks every
//!   relative lookup that follows.
//!
//! The working directory is still one per kernel rather than one per process
//! (`vfs::path`'s `FIXME: move WORKING_DIR to FsEnv`). That is what the VFS
//! offers today; giving each process its own is the next step and does not
//! change this translation.

use crate::{error, mm::user_access, vfs::syscalls as vfs_syscalls};

/// Resolve a relative path against the working directory.
const AT_FDCWD: i32 = -100;

/// `chdir(2)`: move the working directory to `path`.
///
/// # Errors
/// As [`super::sys_path::read_user_path`], plus `ENOENT` when the path does not
/// resolve and `ENOTDIR` when it resolves to something that is not a directory.
pub fn do_chdir(path: usize) -> isize {
    let (buffer, _len) = match super::sys_path::read_user_path(AT_FDCWD, path) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    vfs_syscalls::chdir(buffer.as_ptr() as *const libc::c_char) as isize
}

/// `fchdir(2)`: move the working directory to the one open on `fd`.
///
/// # Errors
/// - [`error::code::EBADF`] — no descriptor `fd`.
/// - [`error::code::ENOTDIR`] — the descriptor names a file, not a directory.
pub fn do_fchdir(fd: i32) -> isize {
    vfs_syscalls::fchdir(fd) as isize
}

/// `getcwd(2)`: copy the absolute working directory into `buf`.
///
/// Returns the number of bytes written *including* the terminator, which is
/// what Linux returns and what `glibc`'s `getcwd` passes on.
///
/// # Errors
/// - [`error::code::EFAULT`] — `buf` is null or leaves user-writable memory.
/// - [`error::code::ERANGE`] — `size` is not larger than the path.
pub fn do_getcwd(buf: usize, size: usize) -> isize {
    if buf == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let cwd = crate::vfs::path::get_working_dir().get_full_path();
    let bytes = cwd.as_bytes();
    if size <= bytes.len() {
        return error::code::ERANGE.to_errno() as isize;
    }
    let mut out = alloc::vec::Vec::with_capacity(bytes.len() + 1);
    out.extend_from_slice(bytes);
    out.push(0);
    match user_access::copy_to_user(root, buf, &out) {
        Ok(()) => out.len() as isize,
        Err(e) => e.to_errno() as isize,
    }
}

// One module per number: the dispatch table names the syscall, and a table
// entry resolves to `handle_context` inside the module of the same name.

pub(crate) mod sys_chdir {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, path, usize);
        super::do_chdir(path) as usize
    }
}

pub(crate) mod sys_fchdir {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        super::do_fchdir(fd) as usize
    }
}

pub(crate) mod sys_getcwd {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, buf, usize);
        map_args!(ctx.args, 1, size, usize);
        super::do_getcwd(buf, size) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's own harness, not the std one: a plain `#[test]` links the
    // std test crate, whose panic handler collides with this crate's.
    use blueos_test_macro::test;

    // The kernel's unit tests run without a user process, so these pin only the
    // checks that must not depend on there being one.
    #[test]
    fn a_null_buffer_or_path_is_refused_before_anything_else() {
        assert_eq!(do_getcwd(0, 64), error::code::EFAULT.to_errno() as isize);
        assert_eq!(do_chdir(0), error::code::EINVAL.to_errno() as isize);
    }

    #[test]
    fn fchdir_of_a_descriptor_that_is_not_open_is_ebadf() {
        // No process means no descriptor table, and "no such descriptor" is
        // the answer every one of those numbers has to share.
        assert_eq!(do_fchdir(9), error::code::EBADF.to_errno() as isize);
    }
}
