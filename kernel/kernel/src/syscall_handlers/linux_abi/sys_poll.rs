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

//! `poll(2)` and `ppoll(2)` on the Linux table.
//!
//! The kernel has had a `poll` since the native table, and every interface
//! that can be waited on already answers [`crate::vfs::syscalls::poll_ready`].
//! What was missing is the number a Linux program actually calls: a C library
//! on the generic ABI does not emit `poll`, it emits `ppoll`, because that is
//! the call it can give a `timespec` and a signal mask. A program waiting in
//! its event loop therefore got `ENOSYS` and spun, while the kernel could
//! already have waited for it.
//!
//! Two transports differ from the native handler, and both are the same two
//! the rest of this table deals with: the descriptor array is in the caller's
//! memory, and so is the `timespec`. Both are moved through
//! [`crate::mm::user_access`] — with the array staged whole, because `revents`
//! has to come back to the same entries it went out in, and a copy per entry
//! would let a caller change the array under the wait.
//!
//! The signal mask is accepted and ignored. Swapping the mask for the duration
//! of the wait would need this kernel to keep two masks per thread and restore
//! one on every path out of the scheduler; the numbers a caller passes here are
//! almost always null, and a mask that is not honoured is better refused than
//! silently dropped — so a non-null mask of the wrong size is `EINVAL`, which
//! is what a caller that cannot express its intent has to hear.

use crate::{
    error,
    mm::user_access,
    syscall_handlers::{poll_slice, Context, POLL_MAX_NFDS},
};
use blueos_header::PollFd;
use core::mem::size_of;

/// Nanoseconds in a millisecond: a `timespec` is seconds plus nanoseconds, and
/// the wait below counts in milliseconds.
const NS_PER_MS: i64 = 1_000_000;

/// The asm-generic LP64 `struct timespec`: two 64-bit fields, no padding.
#[repr(C)]
#[derive(Copy, Clone, Default)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

/// Read the `timespec` a `ppoll` caller passed, as a millisecond timeout.
///
/// A null pointer means "wait until something happens", which is `-1`. A value
/// that has already elapsed stays `0` and does not become negative: a caller
/// asking for two nanoseconds still gets one look at its descriptors, which is
/// the difference between a timeout and a spin.
fn read_timeout(ptr: usize) -> Result<i32, error::Error> {
    if ptr == 0 {
        return Ok(-1);
    }
    let root = user_access::current_root()?;
    let mut stage = Timespec::default();
    // SAFETY: `stage` is a live `Timespec`; the byte view is its own bytes.
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(
            &mut stage as *mut Timespec as *mut u8,
            size_of::<Timespec>(),
        )
    };
    user_access::copy_from_user(root, bytes, ptr)?;
    if stage.sec < 0 || stage.nsec < 0 {
        return Err(error::code::EINVAL);
    }
    let millis = stage
        .sec
        .saturating_mul(1000)
        .saturating_add(stage.nsec.div_ceil(NS_PER_MS));
    Ok(millis.min(i32::MAX as i64) as i32)
}

/// Wait for readiness on the caller's descriptor array.
///
/// The array is staged in full, the wait runs over the staged copy, and the
/// staged copy goes back with its `revents` filled in. A count over
/// [`POLL_MAX_NFDS`] is refused rather than truncated: a caller that asked for
/// more than the kernel will hold in one frame has to hear so.
pub fn do_poll(fds: usize, nfds: usize, timeout_ms: i32) -> isize {
    if nfds > POLL_MAX_NFDS {
        return error::code::EINVAL.to_errno() as isize;
    }
    if nfds != 0 && fds == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut staged = [PollFd::default(); POLL_MAX_NFDS];
    let len = nfds * size_of::<PollFd>();
    if len != 0 {
        // SAFETY: `staged` holds `POLL_MAX_NFDS` entries and `len` covers at
        // most `nfds` of them, which the check above bounded.
        let bytes = unsafe { core::slice::from_raw_parts_mut(staged.as_mut_ptr() as *mut u8, len) };
        if let Err(e) = user_access::copy_from_user(root, bytes, fds) {
            return e.to_errno() as isize;
        }
    }
    let ready = poll_slice(&mut staged[..nfds], timeout_ms);
    if len != 0 {
        // SAFETY: the same array, read as bytes for the way back.
        let bytes = unsafe { core::slice::from_raw_parts(staged.as_ptr() as *const u8, len) };
        if let Err(e) = user_access::copy_to_user(root, fds, bytes) {
            return e.to_errno() as isize;
        }
    }
    ready as isize
}

/// `ppoll(2)`: the wait above, with the caller's `timespec` and signal mask.
fn do_ppoll(fds: usize, nfds: usize, timeout: usize, mask: usize, mask_size: usize) -> isize {
    if mask != 0 && mask_size != size_of::<u64>() {
        return error::code::EINVAL.to_errno() as isize;
    }
    let millis = match read_timeout(timeout) {
        Ok(millis) => millis,
        Err(e) => return e.to_errno() as isize,
    };
    do_poll(fds, nfds, millis)
}

// One module per number: the dispatch table names the syscall, and a table
// entry resolves to `handle_context` inside the module of the same name.

pub(crate) mod sys_poll {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fds, usize);
        map_args!(ctx.args, 1, nfds, usize);
        map_args!(ctx.args, 2, timeout, i32);
        super::do_poll(fds, nfds, timeout) as usize
    }
}

pub(crate) mod sys_ppoll {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fds, usize);
        map_args!(ctx.args, 1, nfds, usize);
        map_args!(ctx.args, 2, timeout, usize);
        map_args!(ctx.args, 3, mask, usize);
        map_args!(ctx.args, 4, mask_size, usize);
        super::do_ppoll(fds, nfds, timeout, mask, mask_size) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's own harness, not the std one: a plain `#[test]` links the
    // std test crate, whose panic handler collides with this crate's.
    use blueos_test_macro::test;

    #[test]
    fn a_count_beyond_the_frame_is_refused() {
        assert_eq!(
            do_poll(0, POLL_MAX_NFDS + 1, 0),
            error::code::EINVAL.to_errno() as isize
        );
    }

    #[test]
    fn a_null_array_with_a_count_is_a_fault() {
        assert_eq!(do_poll(0, 1, 0), error::code::EFAULT.to_errno() as isize);
    }

    #[test]
    fn a_mask_of_the_wrong_size_is_refused_before_the_wait() {
        assert_eq!(
            do_ppoll(0, 0, 0, 1, 4),
            error::code::EINVAL.to_errno() as isize
        );
    }

    #[test]
    fn no_descriptors_and_no_timeout_is_one_immediate_look() {
        // A zero timeout is the case that must return rather than wait: the
        // negative one would sleep until a descriptor that cannot exist woke it.
        assert_eq!(do_poll(0, 0, 0), 0);
    }
}
