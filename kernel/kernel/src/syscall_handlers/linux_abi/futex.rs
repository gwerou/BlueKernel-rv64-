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

//! `futex(2)` — the wait/wake pair every userspace lock is built on.
//!
//! A `pthread_mutex` does not ask the kernel for a lock; it spins on a word in
//! its own memory and calls `futex(FUTEX_WAIT)` only on the slow path, with
//! `FUTEX_WAKE` from the unlocker. Without those two, `pthread_mutex_lock`
//! takes its "no kernel support" path on every contended acquisition and burns
//! a whole time slice spinning — the calls it makes first, `set_tid_address` and
//! `set_robust_list`, were already answered here on that assumption (see
//! [`super::sys_identity`]), and this module is what makes the answer true.
//!
//! The queue is the kernel's own [`atomic_wait_at`] machinery, keyed on the
//! word's **address** rather than on a kernel reference to it: the word belongs
//! to the calling process, so the kernel cannot hold an `&AtomicUsize` and the
//! value is read through [`copy_from_user`], one page-table walk at a time.
//!
//! Two flags need care and neither changes behaviour here:
//!
//! * `FUTEX_PRIVATE_FLAG` says the word is only shared between threads that
//!   share an address space. This kernel has one address space per process, so
//!   private and shared differ only in what the caller promises — the flag is
//!   masked off and the wait is queued either way.
//! * `FUTEX_CLOCK_REALTIME` picks which clock a `_BITSET` timeout counts on.
//!   The bitset operations themselves are not implemented, so the flag can only
//!   arrive on a call that is refused anyway; it is `EINVAL` there, as Linux
//!   has it.
//!
//! The operations this kernel implements are `FUTEX_WAIT` and `FUTEX_WAKE`. The
//! bitmask (`_BITSET`) pair, priority inheritance and the requeue family are
//! refused with `ENOSYS` rather than approximated: a thread that is woken by
//! the wrong `FUTEX_REQUEUE` semantics ends up locking nothing at all, which is
//! worse than a runtime that knows to fall back.

use crate::{
    error,
    mm::user_access,
    sync::atomic_wait::{atomic_wait_at, atomic_wake_at},
    syscall_handlers::posix_timers,
    time::Tick,
};
use core::mem::size_of;

/// Wait while the word still holds `val`.
const FUTEX_WAIT: u32 = 0;
/// Wake up to `val` threads waiting on the word.
const FUTEX_WAKE: u32 = 1;
/// The word is private to one address space; masked off, see the module note.
const FUTEX_PRIVATE_FLAG: u32 = 128;
/// A `_BITSET` timeout counts on the realtime clock instead of the monotonic
/// one.
const FUTEX_CLOCK_REALTIME: u32 = 256;

/// The asm-generic LP64 `struct timespec`, as a timeout arrives here.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LinuxTimespec {
    tv_sec: i64,
    tv_nsec: i64,
}

const NS_PER_SEC: i64 = 1_000_000_000;

/// The queue key for a word.
///
/// Two processes can map unrelated words at the same virtual address, and a
/// wake in one must not reach the other: folding the address-space root into
/// the key keeps them apart, and the same word in the same process always
/// produces the same key.
fn word_key(root: usize, uaddr: usize) -> usize {
    root.rotate_left(17) ^ uaddr
}

/// Read the 32-bit word a futex call names.
///
/// # Errors
/// - [`error::code::EFAULT`] — the word is not in user-readable memory.
fn read_word(root: usize, uaddr: usize) -> Result<u32, error::Error> {
    let mut bytes = [0u8; size_of::<u32>()];
    user_access::copy_from_user(root, &mut bytes, uaddr)?;
    Ok(u32::from_ne_bytes(bytes))
}

/// Read a relative timeout, or `None` when the caller asked to wait forever.
///
/// # Errors
/// - [`error::code::EFAULT`] — `timeout` is non-null and unreadable.
/// - [`error::code::EINVAL`] — `tv_nsec` is outside `[0, 1s)`.
fn read_timeout(root: usize, timeout: usize) -> Result<Option<Tick>, isize> {
    if timeout == 0 {
        return Ok(None);
    }
    let mut raw = [0u8; size_of::<LinuxTimespec>()];
    if let Err(e) = user_access::copy_from_user(root, &mut raw, timeout) {
        return Err(e.to_errno() as isize);
    }
    // SAFETY: `raw` holds exactly the bytes of the struct, and the struct is
    // `repr(C)` of two `i64` with no padding, so every bit pattern is valid.
    let ts: LinuxTimespec = unsafe { core::ptr::read_unaligned(raw.as_ptr().cast()) };
    if ts.tv_sec < 0 || !(0..NS_PER_SEC).contains(&ts.tv_nsec) {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    let ns = ts
        .tv_sec
        .saturating_mul(NS_PER_SEC)
        .saturating_add(ts.tv_nsec);
    // A zero-length wait is still a wait: one tick, so the caller cannot spin
    // through this call without ever yielding.
    Ok(Some(Tick(posix_timers::ticks_from_ns(ns).max(1))))
}

fn do_wait(root: usize, uaddr: usize, val: u32, timeout: usize) -> isize {
    if uaddr & (size_of::<u32>() - 1) != 0 {
        // Linux requires a 4-byte aligned word: an unaligned one would need a
        // read-modify-write that no atomic instruction here provides.
        return error::code::EINVAL.to_errno() as isize;
    }
    let deadline = match read_timeout(root, timeout) {
        Ok(deadline) => deadline.unwrap_or(Tick::MAX),
        Err(errno) => return errno,
    };
    // The check and the queue insert happen inside `atomic_wait_at`, which
    // re-reads the word under the queue lock: a value that changed between here
    // and there is `EAGAIN`, not a lost wakeup.
    match atomic_wait_at(
        word_key(root, uaddr),
        || read_word(root, uaddr).map_or(usize::MAX, |word| word as usize),
        val as usize,
        deadline,
    ) {
        Ok(()) => 0,
        Err(e) => e.to_errno() as isize,
    }
}

fn do_wake(root: usize, uaddr: usize, count: u32) -> isize {
    if uaddr & (size_of::<u32>() - 1) != 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    match atomic_wake_at(word_key(root, uaddr), count as usize) {
        Ok(woken) => woken as isize,
        Err(e) => e.to_errno() as isize,
    }
}

/// What an operation word asks for, once the flags are stripped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Wait,
    Wake,
}

/// Strip the flags and decide what the call is.
///
/// Decoding happens before the calling process is looked at, so a malformed
/// operation is answered the same way whether or not there is a user space
/// behind it.
///
/// # Errors
/// - [`error::code::EINVAL`] — `FUTEX_CLOCK_REALTIME` on a call that takes no
///   clock.
/// - [`error::code::ENOSYS`] — an operation this kernel does not implement.
fn classify(op: u32) -> Result<Action, isize> {
    let realtime = op & FUTEX_CLOCK_REALTIME != 0;
    let action = match op & !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME) {
        FUTEX_WAIT => Action::Wait,
        FUTEX_WAKE => Action::Wake,
        _ => return Err(error::code::ENOSYS.to_errno() as isize),
    };
    if realtime {
        // Only the `_BITSET` forms take a clock, and they are not implemented;
        // Linux rejects the flag on a plain wait or wake instead of ignoring
        // it, and so does this.
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    Ok(action)
}

/// `futex(uaddr, op, val, timeout, uaddr2, val3)`.
///
/// # Errors
/// - [`error::code::EINVAL`] — unaligned `uaddr`, a malformed timeout, or
///   `FUTEX_CLOCK_REALTIME` on a call that cannot honour it.
/// - [`error::code::EFAULT`] — `uaddr` or `timeout` is unreadable.
/// - [`error::code::ENOSYS`] — an operation this kernel does not implement.
/// - `EAGAIN`/`ETIMEDOUT` from `FUTEX_WAIT`, see [`do_wait`].
pub fn do_futex(uaddr: usize, op: u32, val: u32, timeout: usize) -> isize {
    let action = match classify(op) {
        Ok(action) => action,
        Err(errno) => return errno,
    };
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    match action {
        Action::Wait => do_wait(root, uaddr, val, timeout),
        Action::Wake => do_wake(root, uaddr, val),
    }
}

pub(crate) mod sys_futex {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, uaddr, usize);
        // The two 32-bit arguments arrive in 64-bit slots; widen and narrow
        // here rather than transmuting into a `u32`, which would read the wrong
        // half on a big-endian target.
        map_args!(ctx.args, 1, op, usize);
        map_args!(ctx.args, 2, val, usize);
        map_args!(ctx.args, 3, timeout, usize);
        super::do_futex(uaddr, op as u32, val as u32, timeout) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    #[test]
    fn unimplemented_operations_are_refused() {
        // `FUTEX_WAIT_BITSET`: a thread woken under the wrong bitmask semantics
        // would think it owns a lock it does not, so the call is refused.
        assert_eq!(
            classify(FUTEX_WAIT | FUTEX_PRIVATE_FLAG | 8),
            Err(error::code::ENOSYS.to_errno() as isize)
        );
        // `FUTEX_REQUEUE` and the priority-inheritance family likewise.
        assert_eq!(
            classify(3 | FUTEX_PRIVATE_FLAG),
            Err(error::code::ENOSYS.to_errno() as isize)
        );
    }

    #[test]
    fn flags_that_do_not_change_the_wait_are_stripped() {
        assert_eq!(classify(FUTEX_WAIT), Ok(Action::Wait));
        assert_eq!(classify(FUTEX_WAIT | FUTEX_PRIVATE_FLAG), Ok(Action::Wait));
        assert_eq!(classify(FUTEX_WAKE | FUTEX_PRIVATE_FLAG), Ok(Action::Wake));
        // A clock flag on a plain wait is `EINVAL`, as Linux has it.
        assert_eq!(
            classify(FUTEX_WAIT | FUTEX_CLOCK_REALTIME),
            Err(error::code::EINVAL.to_errno() as isize)
        );
    }

    #[test]
    fn different_address_spaces_do_not_share_a_queue() {
        // Same word address, two roots: the keys have to differ, or a wake in
        // one process would reach a waiter in the other.
        assert_ne!(
            word_key(0x8_0000_0000, 0x1000),
            word_key(0x8_0010_0000, 0x1000)
        );
        // And the same word in the same space always keys the same way.
        assert_eq!(
            word_key(0x8_0000_0000, 0x2000),
            word_key(0x8_0000_0000, 0x2000)
        );
    }

    #[test]
    fn a_null_timeout_means_forever() {
        assert!(matches!(read_timeout(0, 0), Ok(None)));
    }
}
