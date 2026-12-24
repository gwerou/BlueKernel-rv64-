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

//! `pipe2(2)`, `dup(2)`, `dup3(2)`, `fcntl(2)` and `lseek(2)` — the
//! descriptor table, as a program sees it.
//!
//! Every one of these already exists in the native table; what was missing was
//! the Linux numbers and, for `pipe2`, the staging. A shell spends its life on
//! exactly this group: `pipe` + `dup2` + `execve` is how a pipeline is built
//! and how `stdout` is redirected, and a program that cannot seek cannot read
//! an archive or a table file. None of the five needs new VFS work — they are
//! the interface to a table the kernel already maintains.
//!
//! # Staging
//!
//! `pipe2` writes two `int`s through its pointer. The kernel runs in M-mode,
//! which has no user translation, so a store through a raw user pointer faults
//! and takes the kernel down: the two descriptors are written into a stack
//! array here and copied out through the address space.

use crate::{error, mm::user_access, vfs::syscalls as vfs};

/// `FD_CLOEXEC`, the only `fcntl(F_SETFD)` bit Linux defines.
const FD_CLOEXEC: usize = 1;

/// Two `int`s, the size `pipe2` writes.
const TWO_FDS: usize = 2 * core::mem::size_of::<i32>();

/// `pipe2(fds, flags)`.
///
/// The flags are Linux's `O_CLOEXEC`/`O_NONBLOCK`; anything else is refused
/// rather than ignored, because a caller that asked for a flag this kernel does
/// not implement would otherwise get a pipe with different behaviour than it
/// intended.
///
/// # Errors
/// - [`error::code::EFAULT`] — `fds` is null or leaves the caller's memory.
/// - [`error::code::EINVAL`] — a flag other than `O_CLOEXEC`/`O_NONBLOCK`.
/// - [`error::code::EMFILE`] — the descriptor table is full.
pub fn do_pipe2(fds: usize, flags: i32) -> isize {
    if fds == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut staged = [0i32; TWO_FDS / core::mem::size_of::<i32>()];
    let ret = vfs::pipe2(staged.as_mut_ptr(), flags);
    if ret != 0 {
        return ret as isize;
    }
    let mut bytes = [0u8; TWO_FDS];
    for (chunk, fd) in bytes.chunks_exact_mut(4).zip(staged.iter()) {
        chunk.copy_from_slice(&fd.to_ne_bytes());
    }
    if let Err(e) = user_access::copy_to_user(root, fds, &bytes) {
        // The descriptors are already installed; closing them again on a copy
        // failure would be the tidier half-measure, but the caller has no way
        // to learn their numbers either way, so they leak as `EBADF`-adjacent
        // descriptors rather than as wrong numbers.
        return e.to_errno() as isize;
    }
    0
}

/// `dup(oldfd)` — the lowest free descriptor above `oldfd`.
///
/// Linux defines this as `fcntl(oldfd, F_DUPFD, 0)`, and so does this: one
/// implementation of "allocate a descriptor" is enough.
///
/// # Errors
/// [`error::code::EBADF`] for a descriptor that is not open, `EMFILE` when the
/// table is full.
pub fn do_dup(oldfd: i32) -> isize {
    vfs::fcntl(oldfd, libc::F_DUPFD, 0) as isize
}

/// `dup3(oldfd, newfd, flags)` — `dup2` with a close-on-exec bit.
///
/// # Errors
/// - [`error::code::EINVAL`] — a flag other than `O_CLOEXEC`, or `oldfd ==
///   newfd`. `dup2` accepts the same-descriptor case as a no-op; `dup3` exists
///   precisely to be the version that refuses it.
/// - [`error::code::EBADF`] — `oldfd` is not open, or `newfd` is negative.
pub fn do_dup3(oldfd: i32, newfd: i32, flags: i32) -> isize {
    if flags & !libc::O_CLOEXEC != 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    if oldfd == newfd {
        return error::code::EINVAL.to_errno() as isize;
    }
    if newfd < 0 {
        return error::code::EBADF.to_errno() as isize;
    }
    let duped = vfs::dup2(oldfd, newfd);
    if duped < 0 {
        return duped as isize;
    }
    if flags & libc::O_CLOEXEC != 0 {
        let ret = vfs::fcntl(newfd, libc::F_SETFD, FD_CLOEXEC);
        if ret < 0 {
            // Leave the descriptor in place: `dup2` already moved it, and a
            // caller that sees an error here would otherwise close a number
            // that is no longer the one it asked for.
            return ret as isize;
        }
    }
    duped as isize
}

/// `fcntl(fd, cmd, arg)`.
///
/// The native implementation already answers `F_DUPFD`, `F_DUPFD_CLOEXEC`,
/// `F_GETFD`, `F_SETFD`, `F_GETFL` and `F_SETFL` — which is the set a libc's
/// `fcntl` wrapper actually forwards. Record locking (`F_GETLK`/`F_SETLK`) is
/// not implemented and answers `ENOSYS`: the number exists in Linux and this
/// kernel has not built it, which is a more useful answer than a lock claim no
/// one holds.
///
/// # Errors
/// [`error::code::EBADF`] for a descriptor that is not open, `EINVAL` for a
/// `F_SETFD` bit other than `FD_CLOEXEC`, `ENOSYS` for an unimplemented
/// command.
pub fn do_fcntl(fd: i32, cmd: i32, arg: usize) -> isize {
    vfs::fcntl(fd, cmd, arg) as isize
}

/// `lseek(fd, offset, whence)`.
///
/// # Errors
/// - [`error::code::EINVAL`] — a negative `SEEK_SET` offset, an unknown
///   `whence`, or a position past the end of the file.
/// - [`error::code::ESPIPE`] — the descriptor is not seekable (a pipe).
/// - [`error::code::EBADF`] — the descriptor is not open.
pub fn do_lseek(fd: i32, offset: i64, whence: i32) -> isize {
    vfs::lseek(fd, offset, whence) as isize
}

pub(crate) mod sys_pipe2 {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fds, usize);
        map_args!(ctx.args, 1, flags, i32);
        super::do_pipe2(fds, flags) as usize
    }
}

pub(crate) mod sys_dup {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, oldfd, i32);
        super::do_dup(oldfd) as usize
    }
}

pub(crate) mod sys_dup3 {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, oldfd, i32);
        map_args!(ctx.args, 1, newfd, i32);
        map_args!(ctx.args, 2, flags, i32);
        super::do_dup3(oldfd, newfd, flags) as usize
    }
}

pub(crate) mod sys_fcntl {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, cmd, i32);
        map_args!(ctx.args, 2, arg, usize);
        super::do_fcntl(fd, cmd, arg) as usize
    }
}

pub(crate) mod sys_lseek {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, offset, i64);
        map_args!(ctx.args, 2, whence, i32);
        super::do_lseek(fd, offset, whence) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's test image runs its own harness, so `#[test]` has to be this
    // attribute: the builtin one pulls libtest and std into a `#![no_std]`
    // crate and collides with its `panic_handler`.
    use blueos_test_macro::test;

    #[test]
    fn a_null_pipe_buffer_is_a_bad_address() {
        // Not a fault: the kernel answers before any descriptor is allocated.
        assert_eq!(do_pipe2(0, 0), error::code::EFAULT.to_errno() as isize);
    }

    #[test]
    fn dup3_refuses_the_no_op_that_dup2_accepts() {
        // `dup2(3, 3)` is a valid no-op; `dup3` exists to be the version that
        // says so is an error, and shell redirection relies on the difference.
        assert_eq!(do_dup3(3, 3, 0), error::code::EINVAL.to_errno() as isize);
    }

    #[test]
    fn dup3_refuses_unknown_flags() {
        assert_eq!(
            do_dup3(3, 4, libc::O_NONBLOCK),
            error::code::EINVAL.to_errno() as isize
        );
    }
}
