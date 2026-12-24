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

//! `symlinkat(2)`, `linkat(2)`, `readlinkat(2)`, `renameat2(2)` — the rest of
//! the path API.
//!
//! The VFS has created symbolic links, hard links and renames for a while; the
//! Linux ABI could not reach any of them, so a program on this table could make
//! a directory and delete a file but not move it, link it, or point at it. Those
//! four numbers close that: creating a tree, moving it and resolving what a
//! symlink says are the remaining things a `cp -r`, a `mv`, or a `tar -x` does
//! with the path API.
//!
//! Every one of them takes `(dirfd, path, ...)`, so all four go through
//! [`super::sys_path::read_user_path`]: one copy of the rule about which
//! descriptors and which paths are accepted, the same one `openat`, `mkdirat`
//! and `newfstatat` use.
//!
//! Two flags are deliberately not ignored:
//!
//! * `linkat`'s `AT_SYMLINK_FOLLOW` decides whether a final symlink in the old
//!   path is linked *itself* (the default) or the file it points at. This
//!   kernel's `link` resolves the whole path, so it can only do the second
//!   kind: asking for the first, with a path that really does end in a symlink,
//!   is refused with `ENOTSUP` instead of quietly linking the target.
//! * `renameat2`'s flags select variants (`RENAME_NOREPLACE`,
//!   `RENAME_EXCHANGE`, `RENAME_WHITEOUT`) that this kernel does not implement.
//!   A caller that asked for "fail if the target exists" and got a rename that
//!   overwrote it has lost a file; so anything but zero flags is `EINVAL`.

use crate::{
    error,
    mm::user_access,
    vfs::{path as vfs_path, syscalls as vfs_syscalls},
};

/// The caller-path reader shared with `openat`, `mkdirat` and `newfstatat`, and
/// the buffer size it hands back.
use super::sys_path::{read_user_path, PATH_MAX};

/// `linkat` may follow a final symlink in the old path.
const AT_SYMLINK_FOLLOW: i32 = 0x400;

/// Read a caller's string into a kernel buffer without resolving it.
///
/// A symlink's *target* is stored exactly as it was written — a relative one
/// stays relative, and it is resolved against the directory the link lives in
/// when somebody follows it, not against the caller's descriptors now. So this
/// is the plain copy, not [`read_user_path`].
///
/// # Errors
/// As the caller's half of [`read_user_path`]: `EFAULT` if the string leaves
/// readable memory, `ENAMETOOLONG` if no terminator within [`PATH_MAX`].
fn read_raw_string(ptr: usize) -> Result<([u8; PATH_MAX], usize), isize> {
    if ptr == 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return Err(e.to_errno() as isize),
    };
    let mut buffer = [0u8; PATH_MAX];
    let len = match user_access::copy_string_from_user(root, &mut buffer, ptr) {
        Ok(len) => len,
        Err(e) => return Err(e.to_errno() as isize),
    };
    buffer[len] = 0;
    Ok((buffer, len))
}

/// Is the last component of `path` a symbolic link?
///
/// Asked without following it, which is what the `linkat` decision needs and
/// what `lookup_path` cannot answer.
fn ends_in_symlink(path: &str) -> bool {
    match vfs_path::lookup_path_nofollow(path) {
        Some(entry) => entry.type_() == crate::vfs::inode_mode::InodeFileType::SymLink,
        None => false,
    }
}

/// `symlinkat(target, newdirfd, linkpath)`.
///
/// `target` is stored verbatim, as Linux stores it: no descriptor is consulted
/// and no component is resolved. Only `linkpath` is resolved against
/// `newdirfd`.
///
/// # Errors
/// As [`read_user_path`] for `linkpath`, plus `EEXIST`, `ENOSPC`, `EROFS` from
/// the filesystem, and `ENOENT` for an empty target.
pub fn do_symlinkat(target: usize, newdirfd: i32, linkpath: usize) -> isize {
    // A null target is answered before anything is read: it is the one argument
    // that says nothing about descriptors or paths, so it is also the only one
    // that can be checked with no caller behind it.
    if target == 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    // The descriptor and the link path are checked next, so a bad `dirfd` is
    // reported as such instead of as whatever the target copy says.
    let (link, _len) = match read_user_path(newdirfd, linkpath) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    let (target, target_len) = match read_raw_string(target) {
        Ok(string) => string,
        Err(errno) => return errno,
    };
    // `create_symlink` would refuse an empty target anyway; answering here keeps
    // the errno the same on every filesystem.
    if target_len == 0 {
        return error::code::ENOENT.to_errno() as isize;
    }
    vfs_syscalls::symlink(
        target.as_ptr() as *const libc::c_char,
        link.as_ptr() as *const libc::c_char,
    ) as isize
}

/// `linkat(olddirfd, oldpath, newdirfd, newpath, flags)`.
///
/// # Errors
/// As [`read_user_path`] for both paths, plus `EEXIST` when the new name is
/// taken, `EXDEV` across filesystems, `EPERM` for a directory, and `ENOTSUP`
/// when `AT_SYMLINK_FOLLOW` is absent but the old path ends in a symlink.
pub fn do_linkat(
    olddirfd: i32,
    oldpath: usize,
    newdirfd: i32,
    newpath: usize,
    flags: i32,
) -> isize {
    if flags & !AT_SYMLINK_FOLLOW != 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    let (old, old_len) = match read_user_path(olddirfd, oldpath) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    let (new, _new_len) = match read_user_path(newdirfd, newpath) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    if flags & AT_SYMLINK_FOLLOW == 0 {
        let Ok(old_str) = core::str::from_utf8(&old[..old_len]) else {
            return error::code::EINVAL.to_errno() as isize;
        };
        // Without the flag Linux links the symlink itself. `link` resolves it,
        // which would silently create a second name for the *target* — a
        // different file than the caller named.
        if ends_in_symlink(old_str) {
            return error::code::ENOTSUP.to_errno() as isize;
        }
    }
    vfs_syscalls::link(
        old.as_ptr() as *const libc::c_char,
        new.as_ptr() as *const libc::c_char,
    ) as isize
}

/// `readlinkat(dirfd, path, buf, bufsiz)`.
///
/// The target is read into a kernel buffer first and then copied out through
/// the caller's page table: on RV64 the kernel runs untranslated, so the
/// `buf` the caller passed is a description of its memory, not an address this
/// code can write through.
///
/// Like Linux, the answer is truncated to `bufsiz` bytes and *not* NUL
/// terminated, so a caller sizes its own buffer or compares the count against
/// `bufsiz` to detect truncation.
///
/// # Errors
/// As [`read_user_path`], plus `EINVAL` for `bufsiz == 0` or a path that is not
/// a symbolic link, and `EFAULT` for a buffer that is not writable.
pub fn do_readlinkat(dirfd: i32, path: usize, buf: usize, bufsiz: usize) -> isize {
    if bufsiz == 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    let (path, _len) = match read_user_path(dirfd, path) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    let mut kernel_buf = [0u8; PATH_MAX];
    let n = vfs_syscalls::readlink(
        path.as_ptr() as *const libc::c_char,
        kernel_buf.as_mut_ptr(),
        PATH_MAX,
    );
    if n < 0 {
        return n;
    }
    let n = (n as usize).min(bufsiz);
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    match user_access::copy_to_user(root, buf, &kernel_buf[..n]) {
        Ok(()) => n as isize,
        Err(e) => e.to_errno() as isize,
    }
}

/// `renameat2(olddirfd, oldpath, newdirfd, newpath, flags)`.
///
/// `flags` must be zero: the three variants Linux defines are not implemented
/// here, and the one that matters most — `RENAME_NOREPLACE` — would be a data
/// loss if it were silently treated as a plain rename.
///
/// # Errors
/// As [`read_user_path`] for both paths, plus `EINVAL` for non-zero flags,
/// `ENOENT`, `ENOTEMPTY`, `EXDEV` from the filesystem.
pub fn do_renameat2(
    olddirfd: i32,
    oldpath: usize,
    newdirfd: i32,
    newpath: usize,
    flags: u32,
) -> isize {
    if flags != 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    let (old, _old_len) = match read_user_path(olddirfd, oldpath) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    let (new, _new_len) = match read_user_path(newdirfd, newpath) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    vfs_syscalls::rename(
        old.as_ptr() as *const libc::c_char,
        new.as_ptr() as *const libc::c_char,
    ) as isize
}

// One module per number, as the rest of this table does: the dispatch entry
// names the module, and the module's `handle_context` reads the arguments.

pub(crate) mod sys_symlinkat {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, target, usize);
        map_args!(ctx.args, 1, newdirfd, i32);
        map_args!(ctx.args, 2, linkpath, usize);
        super::do_symlinkat(target, newdirfd, linkpath) as usize
    }
}

pub(crate) mod sys_linkat {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, olddirfd, i32);
        map_args!(ctx.args, 1, oldpath, usize);
        map_args!(ctx.args, 2, newdirfd, i32);
        map_args!(ctx.args, 3, newpath, usize);
        map_args!(ctx.args, 4, flags, i32);
        super::do_linkat(olddirfd, oldpath, newdirfd, newpath, flags) as usize
    }
}

pub(crate) mod sys_readlinkat {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, dirfd, i32);
        map_args!(ctx.args, 1, path, usize);
        map_args!(ctx.args, 2, buf, usize);
        map_args!(ctx.args, 3, bufsiz, usize);
        super::do_readlinkat(dirfd, path, buf, bufsiz) as usize
    }
}

pub(crate) mod sys_renameat2 {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, olddirfd, i32);
        map_args!(ctx.args, 1, oldpath, usize);
        map_args!(ctx.args, 2, newdirfd, i32);
        map_args!(ctx.args, 3, newpath, usize);
        map_args!(ctx.args, 4, flags, u32);
        super::do_renameat2(olddirfd, oldpath, newdirfd, newpath, flags) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's test image runs its own harness, so `#[test]` has to be this
    // attribute: the builtin one pulls libtest and std into a `#![no_std]`
    // crate and collides with its `panic_handler`.
    use blueos_test_macro::test;

    /// `AT_FDCWD`, spelled here so the tests read like the call sites.
    const AT_FDCWD: i32 = super::super::sys_path::AT_FDCWD;

    // The flag checks run before any caller memory is touched, so they are the
    // part of this module that can be pinned without a user process.
    #[test]
    fn linkat_refuses_flags_it_does_not_implement() {
        // `AT_EMPTY_PATH` (0x1000) and the reserved bits: a caller that asked
        // for something this kernel does not do learns so, instead of getting a
        // link with different rules.
        assert_eq!(
            do_linkat(AT_FDCWD, 0x1000, AT_FDCWD, 0x2000, 0x1000),
            error::code::EINVAL.to_errno() as isize
        );
    }

    #[test]
    fn renameat2_refuses_every_variant_it_does_not_implement() {
        // `RENAME_NOREPLACE` (1) above all: answering it with a plain rename
        // would overwrite the file the caller asked to keep.
        assert_eq!(
            do_renameat2(AT_FDCWD, 0x1000, AT_FDCWD, 0x2000, 1),
            error::code::EINVAL.to_errno() as isize
        );
        assert_eq!(
            do_renameat2(AT_FDCWD, 0x1000, AT_FDCWD, 0x2000, 2),
            error::code::EINVAL.to_errno() as isize
        );
    }

    #[test]
    fn readlinkat_needs_a_buffer() {
        // Linux answers a zero-sized buffer with `EINVAL` before it looks at
        // anything else; doing the same keeps the two tables' answers alike.
        assert_eq!(
            do_readlinkat(AT_FDCWD, 0x1000, 0x2000, 0),
            error::code::EINVAL.to_errno() as isize
        );
    }

    #[test]
    fn a_null_target_is_invalid() {
        // Checked before the link path is read, so no caller is needed.
        assert_eq!(
            do_symlinkat(0, AT_FDCWD, 0x1000),
            error::code::EINVAL.to_errno() as isize
        );
    }
}
