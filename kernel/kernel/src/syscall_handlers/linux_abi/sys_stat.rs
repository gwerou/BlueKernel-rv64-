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

//! `newfstatat(2)` and `fstat(2)`: file metadata in the asm-generic LP64
//! `struct stat`.
//!
//! The kernel's own [`Stat`] mirrors the layout its C library was built
//! against, which is not the layout a RISC-V Linux binary expects: asm-generic
//! orders `st_size` *before* the timestamps and spends no padding on it, so a
//! straight copy would put the size where the caller reads `st_blksize`. This
//! module owns the 128-byte layout instead of reusing `libc::stat`, and a unit
//! test pins the offsets that matter.
//!
//! Both entry points answer from the same [`FileAttr`] the native table reports,
//! so a program mixing the two sees one inode rather than two.

use crate::{
    error,
    mm::user_access,
    syscall_handlers::Context,
    vfs::{syscalls as vfs_syscalls, FileAttr},
};
use core::{mem::size_of, time::Duration};

/// `newfstatat` resolves a relative path against this descriptor.
const AT_FDCWD: i32 = -100;

/// Longest accepted path, terminator included; same cap as `openat`.
const PATH_MAX: usize = 256;

/// The asm-generic LP64 `struct stat`.
///
/// Field order and widths are the ABI, not a preference: `mode` sits at offset
/// 16, `size` at 48 and the struct is 128 bytes. Every explicit padding field is
/// written as zero so the bytes copied to user memory are fully initialised.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LinuxStat {
    st_dev: u64,
    st_ino: u64,
    st_mode: u32,
    st_nlink: u32,
    st_uid: u32,
    st_gid: u32,
    st_rdev: u64,
    __pad1: u64,
    st_size: i64,
    st_blksize: i32,
    __pad2: i32,
    st_blocks: i64,
    st_atime: i64,
    st_atime_nsec: i64,
    st_mtime: i64,
    st_mtime_nsec: i64,
    st_ctime: i64,
    st_ctime_nsec: i64,
    __unused: [i32; 2],
}

/// Split a kernel [`Duration`] into the `(seconds, nanoseconds)` pair the
/// struct stores in two separate fields.
fn split(time: Duration) -> (i64, i64) {
    (time.as_secs() as i64, time.subsec_nanos() as i64)
}

impl From<FileAttr> for LinuxStat {
    fn from(attr: FileAttr) -> Self {
        let (atime, atime_nsec) = split(attr.atime);
        let (mtime, mtime_nsec) = split(attr.mtime);
        let (ctime, ctime_nsec) = split(attr.ctime);
        Self {
            st_dev: attr.dev as u64,
            st_ino: attr.ino as u64,
            st_mode: attr.mode as u32,
            st_nlink: attr.nlinks,
            st_uid: attr.uid,
            st_gid: attr.gid,
            st_rdev: attr.rdev as u64,
            // 512-byte units, which is what `st_blocks` means.
            st_blocks: (attr.blocks * (attr.blk_size / 512)) as i64,
            st_size: attr.size as i64,
            st_blksize: attr.blk_size as i32,
            st_atime: atime,
            st_atime_nsec: atime_nsec,
            st_mtime: mtime,
            st_mtime_nsec: mtime_nsec,
            st_ctime: ctime,
            st_ctime_nsec: ctime_nsec,
            ..Default::default()
        }
    }
}

impl LinuxStat {
    /// The struct as bytes, ready for the copy into user memory.
    ///
    /// Going through a byte view rather than a typed store means the caller's
    /// pointer never has to be 8-byte aligned, which `struct stat` does not
    /// promise: the ABI only requires natural alignment of each member, and a
    /// caller on a packed buffer is within its rights.
    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `Self` is `repr(C)` and fully initialised, and the returned
        // slice borrows `self` for exactly its lifetime.
        unsafe { core::slice::from_raw_parts(self as *const Self as *const u8, size_of::<Self>()) }
    }
}

/// Copy `stat` out to `buf`.
fn write_out(root: usize, buf: usize, stat: &LinuxStat) -> isize {
    match user_access::copy_to_user(root, buf, stat.as_bytes()) {
        Ok(()) => 0,
        Err(e) => e.to_errno() as isize,
    }
}

/// `newfstatat(2)`. `path == 0` means "the descriptor itself", which is how the
/// call expresses `fstat` when the caller has no path.
///
/// # Errors
/// - [`error::code::EINVAL`] — the path is empty, relative, or `dirfd` is not
///   `AT_FDCWD`; `flags` other than 0 are refused because `AT_SYMLINK_NOFOLLOW`
///   and `AT_NO_AUTOMOUNT` have no meaning here yet.
/// - [`error::code::EFAULT`] — the path or the result leaves user memory.
/// - [`error::code::ENOENT`] — the path does not resolve.
pub fn do_newfstatat(dirfd: i32, path: usize, buf: usize, flags: usize) -> isize {
    if buf == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    if path == 0 {
        return do_fstat(dirfd, buf);
    }
    if dirfd != AT_FDCWD || flags != 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    let mut buffer = [0u8; PATH_MAX];
    let len = match user_access::copy_string_from_user(root, &mut buffer, path) {
        Ok(len) => len,
        Err(e) => return e.to_errno() as isize,
    };
    if len == 0 || buffer[0] != b'/' {
        return error::code::EINVAL.to_errno() as isize;
    }
    buffer[len] = 0;
    let name = match core::str::from_utf8(&buffer[..len]) {
        Ok(name) => name,
        Err(_) => return error::code::EINVAL.to_errno() as isize,
    };
    let Some(attr) = vfs_syscalls::path_attr(name) else {
        return error::code::ENOENT.to_errno() as isize;
    };
    write_out(root, buf, &LinuxStat::from(attr))
}

/// `fstat(2)`.
///
/// # Errors
/// - [`error::code::EBADF`] — no descriptor `fd`.
/// - [`error::code::EFAULT`] — the result buffer leaves user memory.
pub fn do_fstat(fd: i32, buf: usize) -> isize {
    if buf == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let Some(attr) = vfs_syscalls::file_attr_of(fd) else {
        return error::code::EBADF.to_errno() as isize;
    };
    write_out(root, buf, &LinuxStat::from(attr))
}

pub(crate) mod sys_newfstatat {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, dirfd, i32);
        map_args!(ctx.args, 1, path, usize);
        map_args!(ctx.args, 2, buf, usize);
        map_args!(ctx.args, 3, flags, usize);
        super::do_newfstatat(dirfd, path, buf, flags) as usize
    }
}

pub(crate) mod sys_fstat {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, buf, usize);
        super::do_fstat(fd, buf) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;
    use core::ptr::addr_of;

    /// The layout is the ABI. If a field moves, a caller reads the wrong number
    /// out of a buffer the kernel filled correctly — the hardest kind of bug to
    /// see, so the offsets are asserted rather than trusted.
    #[test]
    fn layout_matches_the_asm_generic_stat() {
        let stat = LinuxStat::default();
        let base = addr_of!(stat) as usize;
        let offset = |field: *const u8| field as usize - base;
        assert_eq!(size_of::<LinuxStat>(), 128);
        assert_eq!(offset(addr_of!(stat.st_mode) as *const u8), 16);
        assert_eq!(offset(addr_of!(stat.st_uid) as *const u8), 24);
        assert_eq!(offset(addr_of!(stat.st_rdev) as *const u8), 32);
        assert_eq!(offset(addr_of!(stat.st_size) as *const u8), 48);
        assert_eq!(offset(addr_of!(stat.st_blocks) as *const u8), 64);
        assert_eq!(offset(addr_of!(stat.st_atime) as *const u8), 72);
        assert_eq!(offset(addr_of!(stat.st_ctime_nsec) as *const u8), 112);
    }

    /// A zeroed struct must copy out as 128 zero bytes: every padding field is
    /// explicit, so nothing uninitialised reaches user memory.
    #[test]
    fn zeroed_stat_has_no_uninitialised_bytes() {
        let stat = LinuxStat::default();
        assert!(stat.as_bytes().iter().all(|b| *b == 0));
    }

    /// Timestamps split into whole seconds plus nanoseconds, never a truncated
    /// or sign-flipped value.
    #[test]
    fn durations_split_into_seconds_and_nanoseconds() {
        assert_eq!(split(Duration::new(5, 250)), (5, 250));
        assert_eq!(split(Duration::new(0, 0)), (0, 0));
        assert_eq!(
            split(Duration::new(1_700_000_000, 999_999_999)),
            (1_700_000_000, 999_999_999)
        );
    }
}
