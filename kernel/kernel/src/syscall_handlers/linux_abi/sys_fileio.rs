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

//! `readv(2)`, `pread64(2)`, `pwrite64(2)`, `truncate(2)` and `ftruncate(2)` —
//! the reading and resizing half of file I/O.
//!
//! `writev` had a number but its mirror did not, so a program could gather a
//! write into one call and still had to scatter its reads by hand; and neither
//! positional call existed, which is how an archive reader or a loader reaches
//! a header a thousand bytes into a file without disturbing the offset another
//! reader depends on. Resizing is the same story for anything that writes a
//! placeholder and fills it in later.
//!
//! Every one of these reuses the native implementation. The only work here is
//! the staging: the kernel runs identity-mapped in machine mode, so a user
//! buffer cannot be handed to the driver, and each call copies through the same
//! 256-byte stack stage `read(2)` and `writev(2)` already use.

use crate::{error, mm::user_access, syscall_handlers::Context};

/// `struct iovec` on the asm-generic LP64 table: `base` then `len`, 64 bits each.
const IOV_LEN: usize = 16;

/// `UIO_MAXIOV`: most entries one call may carry.
const IOV_MAX: usize = 1024;

/// Bytes staged per inner transfer, matching the `read(2)`/`write(2)` handlers.
const STAGE: usize = 256;

fn read_word(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

/// `readv(fd, iov, count)` — scatter the descriptor's bytes into several
/// buffers under one call.
///
/// A short inner read ends the scatter and the byte count so far is returned,
/// which is `readv(2)`'s contract: the caller compares it against the total and
/// retries. The array is read one entry at a time because it can be longer than
/// any buffer this kernel will allocate for it, and a page boundary in the
/// middle of it must not matter.
///
/// # Errors
/// - [`error::code::EINVAL`] — more than [`IOV_MAX`] entries.
/// - [`error::code::EFAULT`] — the array or one of the buffers leaves
///   user-writable memory, or a buffer base is null.
pub fn do_readv(fd: i32, iov: usize, count: usize) -> isize {
    if count > IOV_MAX {
        return error::code::EINVAL.to_errno() as isize;
    }
    if count == 0 {
        return 0;
    }
    if iov == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut total: isize = 0;
    for index in 0..count {
        let Some(at) = index
            .checked_mul(IOV_LEN)
            .and_then(|offset| iov.checked_add(offset))
        else {
            return error::code::EFAULT.to_errno() as isize;
        };
        let mut entry = [0u8; IOV_LEN];
        if let Err(e) = user_access::copy_from_user(root, &mut entry, at) {
            return if total > 0 {
                total
            } else {
                e.to_errno() as isize
            };
        }
        let base = read_word(&entry, 0) as usize;
        let len = read_word(&entry, 8) as usize;
        if len == 0 {
            continue;
        }
        if base == 0 {
            return error::code::EFAULT.to_errno() as isize;
        }
        let mut done = 0usize;
        while done < len {
            let chunk = (len - done).min(STAGE);
            let Some(into) = base.checked_add(done) else {
                return error::code::EFAULT.to_errno() as isize;
            };
            let mut stage = [0u8; STAGE];
            let got = super::super::vfs_syscalls::read_into(fd, &mut stage[..chunk]);
            if got < 0 {
                return if total > 0 { total } else { got };
            }
            let got = got as usize;
            if got == 0 {
                // End of file: the scatter stops here and the caller sees how
                // much it actually got.
                return total;
            }
            if let Err(e) = user_access::copy_to_user(root, into, &stage[..got]) {
                return if total > 0 {
                    total
                } else {
                    e.to_errno() as isize
                };
            }
            total += got as isize;
            done += got;
            if got < chunk {
                return total;
            }
        }
    }
    total
}

/// `pread64(fd, buf, count, offset)` — read without moving the file offset.
///
/// The offset is what makes this different from `read`: a loader maps several
/// segments of one descriptor, and an archive reader jumps back to a header
/// while another cursor walks the data.
///
/// # Errors
/// - [`error::code::EINVAL`] — a negative offset, a null buffer.
/// - [`error::code::EFAULT`] — the destination leaves user-writable memory.
pub fn do_pread64(fd: i32, buf: usize, count: usize, offset: i64) -> isize {
    if buf == 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    if offset < 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    if count == 0 {
        return 0;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut stage = [0u8; STAGE];
    let want = count.min(STAGE);
    let got = super::super::vfs_syscalls::pread(fd, stage.as_mut_ptr(), want, offset);
    if got <= 0 {
        return got;
    }
    let got = got as usize;
    match user_access::copy_to_user(root, buf, &stage[..got]) {
        Ok(()) => got as isize,
        Err(e) => e.to_errno() as isize,
    }
}

/// `pwrite64(fd, buf, count, offset)` — write without moving the file offset.
///
/// # Errors
/// - [`error::code::EINVAL`] — a negative offset, a null buffer.
/// - [`error::code::EFAULT`] — the source leaves user-readable memory.
pub fn do_pwrite64(fd: i32, buf: usize, count: usize, offset: i64) -> isize {
    if buf == 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    if offset < 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    if count == 0 {
        return 0;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut stage = [0u8; STAGE];
    let want = count.min(STAGE);
    if let Err(e) = user_access::copy_from_user(root, &mut stage[..want], buf) {
        return e.to_errno() as isize;
    }
    super::super::vfs_syscalls::pwrite(fd, stage.as_ptr(), want, offset)
}

/// `ftruncate(fd, length)`.
///
/// # Errors
/// - [`error::code::EINVAL`] — a negative length, or a descriptor that is not a
///   regular file (a pipe cannot be resized).
/// - [`error::code::EBADF`] — the descriptor is not open.
pub fn do_ftruncate(fd: i32, length: i64) -> isize {
    if length < 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    super::super::vfs_syscalls::ftruncate(fd, length as libc::off_t) as isize
}

/// `truncate(path, length)` — the same by name rather than by descriptor.
///
/// # Errors
/// As [`do_ftruncate`], plus `ENOENT` for a path that does not resolve and
/// `EISDIR` for a directory.
pub fn do_truncate(path: usize, length: i64) -> isize {
    if length < 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    let (buffer, _len) = match super::sys_path::read_user_path(super::sys_path::AT_FDCWD, path) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    super::super::vfs_syscalls::truncate(
        buffer.as_ptr() as *const libc::c_char,
        length as libc::off_t,
    ) as isize
}

pub(crate) mod sys_readv {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, iov, usize);
        map_args!(ctx.args, 2, count, usize);
        super::do_readv(fd, iov, count) as usize
    }
}

pub(crate) mod sys_pread64 {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, buf, usize);
        map_args!(ctx.args, 2, count, usize);
        map_args!(ctx.args, 3, offset, i64);
        super::do_pread64(fd, buf, count, offset) as usize
    }
}

pub(crate) mod sys_pwrite64 {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, buf, usize);
        map_args!(ctx.args, 2, count, usize);
        map_args!(ctx.args, 3, offset, i64);
        super::do_pwrite64(fd, buf, count, offset) as usize
    }
}

pub(crate) mod sys_ftruncate {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, length, i64);
        super::do_ftruncate(fd, length) as usize
    }
}

pub(crate) mod sys_truncate {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, path, usize);
        map_args!(ctx.args, 1, length, i64);
        super::do_truncate(path, length) as usize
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
    fn an_iovec_array_beyond_the_limit_is_refused() {
        // The count is checked before the array is touched, so a caller that
        // miscounted entries learns that without the kernel walking memory it
        // was never given.
        assert_eq!(
            do_readv(0, 0x1000, IOV_MAX + 1),
            error::code::EINVAL.to_errno() as isize
        );
    }

    #[test]
    fn a_null_buffer_is_invalid_before_the_offset_is_looked_at() {
        assert_eq!(
            do_pread64(0, 0, 8, 0),
            error::code::EINVAL.to_errno() as isize
        );
        assert_eq!(
            do_pwrite64(0, 0, 8, 0),
            error::code::EINVAL.to_errno() as isize
        );
    }

    #[test]
    fn a_negative_length_cannot_resize_a_file() {
        assert_eq!(do_ftruncate(0, -1), error::code::EINVAL.to_errno() as isize);
        assert_eq!(do_truncate(0, -1), error::code::EINVAL.to_errno() as isize);
    }
}
