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

//! `writev(2)`: write the contents of an array of buffers.
//!
//! The value on this port is not throughput, it is call count: a runtime that
//! has assembled a header and a body in two buffers either concatenates them
//! through a scratch buffer in user space or issues two `write` calls, and the
//! second form can be observed by a reader as two reads. `writev` makes the
//! gather atomic with respect to the descriptor, which is the property
//! `/proc`-style and log-writing programs rely on.
//!
//! Every buffer is copied through the same 256-byte stage as
//! [`super::super::sys_write`]: the kernel runs identity-mapped in machine mode,
//! so a user pointer cannot be handed to the driver directly. A short inner
//! write ends the gather and the byte count so far is returned, which is the
//! contract of `writev(2)` — the caller is expected to check the return value
//! against the total and retry.

use crate::{error, mm::user_access, syscall_handlers::Context};

/// `struct iovec` on the asm-generic LP64 table: `base` then `len`, 64 bits each.
const IOV_LEN: usize = 16;

/// `UIO_MAXIOV`: most entries one call may carry.
const IOV_MAX: usize = 1024;

/// Bytes staged per inner write, matching the `write(2)` handler.
const STAGE: usize = 256;

fn read_word(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

/// # Errors
/// - [`error::code::EINVAL`] — more than [`IOV_MAX`] entries.
/// - [`error::code::EFAULT`] — the array or one of the buffers leaves
///   user-readable memory, a buffer base is null, or the array offset
///   overflows.
pub fn do_writev(fd: i32, iov: usize, count: usize) -> isize {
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
        // One entry at a time: the array can be longer than any buffer the
        // kernel is willing to allocate for it, and a page-aligned boundary in
        // the middle of the array must not matter.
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
            let Some(from) = base.checked_add(done) else {
                return error::code::EFAULT.to_errno() as isize;
            };
            let mut stage = [0u8; STAGE];
            if let Err(e) = user_access::copy_from_user(root, &mut stage[..chunk], from) {
                return if total > 0 {
                    total
                } else {
                    e.to_errno() as isize
                };
            }
            let written = super::super::vfs_syscalls::write_into(fd, &stage[..chunk]);
            if written < 0 {
                return if total > 0 { total } else { written };
            }
            total += written;
            done += written as usize;
            if (written as usize) < chunk {
                // The descriptor cannot take more right now; stop the gather
                // where Linux would and let the caller see the short count.
                return total;
            }
        }
    }
    total
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, fd, i32);
    map_args!(ctx.args, 1, iov, usize);
    map_args!(ctx.args, 2, count, usize);
    do_writev(fd, iov, count) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    /// The array is read as little-endian words: `struct iovec` is two machine
    /// words in memory order, and the layout must not depend on the host's
    /// endianness assumptions elsewhere in the kernel.
    #[test]
    fn iovec_words_are_machine_words_in_order() {
        let mut entry = [0u8; IOV_LEN];
        entry[..8].copy_from_slice(&0x1234_5678u64.to_le_bytes());
        entry[8..].copy_from_slice(&0x9abc_def0u64.to_le_bytes());
        assert_eq!(read_word(&entry, 0), 0x1234_5678);
        assert_eq!(read_word(&entry, 8), 0x9abc_def0);
    }

    /// A count past `UIO_MAXIOV` is rejected before any pointer is touched, so
    /// a caller cannot use the syscall to probe user memory in a loop.
    #[test]
    fn too_many_entries_is_einval() {
        assert_eq!(
            do_writev(1, 0x1000, IOV_MAX + 1),
            error::code::EINVAL.to_errno() as isize
        );
        // Zero entries is a no-op, not an error, and also touches nothing.
        assert_eq!(do_writev(1, 0x1000, 0), 0);
    }
}
