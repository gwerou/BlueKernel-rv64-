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
//! `copy_string_from_user` walks it through the process root
//! table into a stack buffer first. What is left is the VFS open that the
//! native ABI already uses, so both tables end up at the same inode — once the
//! flags have been translated, which they have to be: see
//! [`translate_open_flags`].
//!
//! Only `AT_FDCWD` with an absolute path is accepted. A relative path needs
//! either a directory descriptor or the process working directory, and neither
//! is plumbed to this entry point yet — rejecting is better than resolving
//! against an address the caller did not ask for.

use crate::syscall_handlers::{linux_abi::sys_path, Context};

/// The Linux `open` flag bits this entry point translates.
///
/// The values below are the RISC-V/asm-generic ones, i.e. what a Linux binary
/// actually passes. They are written out rather than taken from `libc`, because
/// `libc` here describes *this* kernel's native flags, and the two sets do not
/// agree — that disagreement is the bug this translation exists to fix:
///
/// | bit            | Linux    | native   |
/// |----------------|----------|----------|
/// | `O_CREAT`      | `0o100`  | `0o1000` |
/// | `O_EXCL`       | `0o200`  | `0o4000` |
/// | `O_TRUNC`      | `0o1000` | `0o2000` |
/// | `O_APPEND`     | `0o2000` | `0o10`   |
/// | `O_NONBLOCK`   | `0o4000` | `0o40000`|
/// | `O_DIRECTORY`  | `0o200000`| `0o10000000`|
/// | `O_NOFOLLOW`   | `0o400000`| `0o4000000`|
///
/// Passed through unchanged, a Linux `O_TRUNC` (`0o1000`) is the native
/// `O_CREAT` and a Linux `O_APPEND` (`0o2000`) is the native `O_TRUNC`: a
/// program asking to append a line silently truncated the file, or a program
/// asking to truncate one silently created it. Nothing failed, which is why
/// this went unnoticed until a program tried to *create* a file and was told
/// `ENOENT`.
const LINUX_O_CREAT: usize = 0o100;
const LINUX_O_EXCL: usize = 0o200;
const LINUX_O_TRUNC: usize = 0o1000;
const LINUX_O_APPEND: usize = 0o2000;
const LINUX_O_NONBLOCK: usize = 0o4000;
const LINUX_O_DIRECTORY: usize = 0o200000;
const LINUX_O_NOFOLLOW: usize = 0o400000;
/// `O_ACCMODE`: the access mode bits are the same in both tables.
const O_ACCMODE: usize = 0o3;

/// Rewrite Linux `open` flags into the native ones the VFS tests.
///
/// Bits this translation does not know are dropped, which is what the VFS's own
/// `from_bits_truncate` would do anyway; the difference is that every bit that
/// *is* known now means the same thing on both sides.
pub(super) fn translate_open_flags(linux: usize) -> i32 {
    let mut native = (linux & O_ACCMODE) as i32;
    let mut maps = |bit: usize, to: i32| {
        if linux & bit != 0 {
            native |= to;
        }
    };
    maps(LINUX_O_CREAT, libc::O_CREAT);
    maps(LINUX_O_EXCL, libc::O_EXCL);
    maps(LINUX_O_TRUNC, libc::O_TRUNC);
    maps(LINUX_O_APPEND, libc::O_APPEND);
    maps(LINUX_O_NONBLOCK, libc::O_NONBLOCK);
    maps(LINUX_O_DIRECTORY, libc::O_DIRECTORY);
    maps(LINUX_O_NOFOLLOW, libc::O_NOFOLLOW);
    native
}

/// # Errors
/// - [`crate::error::code::EINVAL`] — `dirfd` is not `AT_FDCWD`, the path is
///   null or relative, or the calling thread has no process.
/// - [`crate::error::code::EFAULT`] — the path leaves user-readable memory.
/// - [`crate::error::code::ENAMETOOLONG`] — no terminator within
///   `sys_path::PATH_MAX`.
/// - Whatever the VFS reports for the lookup.
///
/// The three `…at` calls that also take a path (`mkdirat`, `unlinkat`,
/// `faccessat`) share `sys_path::read_user_path`, so a path this call accepts is
/// a path they accept. The `flags` translation is this call's own problem: it is
/// the only entry point that takes them.
pub fn do_openat(dirfd: i32, path: usize, flags: usize, mode: usize) -> isize {
    let (buffer, _len) = match sys_path::read_user_path(dirfd, path) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    let native_flags = translate_open_flags(flags);
    // A creating open is where `umask(2)` bites: the mode the caller asked for
    // has the process's mask cleared out of it before the VFS sees it. A plain
    // open of something that exists does not create anything and its mode is
    // ignored by the VFS, so applying the mask there changes nothing.
    let mode = if native_flags & libc::O_CREAT != 0 {
        super::sys_fsinfo::apply_umask(mode)
    } else {
        mode
    };
    super::super::vfs_syscalls::open(
        buffer.as_ptr() as *const libc::c_char,
        native_flags as libc::c_int,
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

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    // The trap this translation exists for: the two flag sets overlap in value
    // but not in meaning, so a pass-through is silently wrong rather than
    // rejected.
    #[test]
    fn truncate_is_not_create() {
        assert_eq!(
            translate_open_flags(LINUX_O_TRUNC),
            libc::O_TRUNC,
            "Linux O_TRUNC must not arrive as the native O_CREAT"
        );
        assert_eq!(
            translate_open_flags(LINUX_O_APPEND),
            libc::O_APPEND,
            "Linux O_APPEND must not arrive as the native O_TRUNC"
        );
    }

    #[test]
    fn access_mode_and_unknown_bits() {
        // `O_RDWR` is `2` in both tables.
        assert_eq!(translate_open_flags(2), 2);
        assert_eq!(translate_open_flags(2 | LINUX_O_CREAT), 2 | libc::O_CREAT);
        // A bit neither table knows is dropped instead of reaching the VFS.
        assert_eq!(translate_open_flags(1 << 24), 0);
    }
}
