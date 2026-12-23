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

//! Process identity: `getpid(2)`, `gettid(2)`, `getppid(2)`, the `get?id(2)`
//! family, `getgroups(2)`, `set_tid_address(2)` and `set_robust_list(2)`.
//!
//! A C runtime issues these from its startup code, before `main`, and keeps the
//! answers: `getpid` caches the process id, `gettid` names the thread in its
//! self-description, `set_tid_address` registers the word to clear when the
//! thread dies and `set_robust_list` registers the futex list pthread walks to
//! repair a mutex whose owner died. The kernel already holds the two numbers the
//! first pair asks for, so answering `ENOSYS` — what the table did while it held
//! only the file and memory calls — was throwing away state it had.
//!
//! Two of the four take a pointer, and the two are treated differently:
//!
//! * Clearing the `set_tid_address` word is the death notification
//!   `pthread_join` blocks on, and the kernel can now deliver it: the pointer
//!   is stored on the thread, and the retirement path zeroes the word and wakes
//!   its queue (see [`crate::sync::atomic_wait::clear_word_and_wake`]). This is
//!   the same mechanism `clone(2)`'s `CLONE_CHILD_CLEARTID` uses, because it is
//!   the same guarantee.
//! * `set_robust_list` registers the repair list for robust mutexes. The futex
//!   operations that walk it (`FUTEX_LOCK_PI`, `FUTEX_CMP_REQUEUE_PI`) are
//!   still `ENOSYS`, so the registration succeeds and changes nothing; a dead
//!   owner loses the mutex repair, which is a guarantee the kernel does not
//!   claim. Refusing the call would be worse than accepting it: pthreads takes
//!   its "no kernel support" fallback on *every* lock operation for the life of
//!   the process, while accepting costs only the recovery path on a thread that
//!   dies holding a lock.

use crate::error;

/// The calling process's id.
///
/// `EPERM` when the caller has no process: a bare kernel thread has no pid to
/// report, and `0` is a value no C runtime expects back from `getpid` — it is
/// the "not initialised" sentinel several of them test for.
pub(super) fn process_id() -> isize {
    crate::process::current_process()
        .map(|p| p.pid().0 as isize)
        .unwrap_or(error::code::EPERM.to_errno() as isize)
}

/// The calling thread's id, read from the scheduler's own numbering.
///
/// This is the number the native `GetTid` syscall returns, so a program mixing
/// the two tables sees one identity rather than two.
pub(super) fn thread_id() -> isize {
    crate::scheduler::current_thread().tid() as isize
}

/// The calling process's parent id, `0` at the root of the tree.
///
/// POSIX lets a shell export `$PPID` and lets a program ask "was I started by
/// the job control shell?", so `ENOSYS` here costs more than one missing
/// number: a shell that cannot read it either exports an empty variable or
/// takes a fallback path that reports the wrong one. `0` is the defined answer
/// for "no parent", which is exactly the root process's situation.
pub(super) fn parent_id() -> isize {
    crate::process::current_process()
        .and_then(|p| p.parent())
        .map(|p| p.pid().0 as isize)
        .unwrap_or(0)
}

/// The user and group ids this kernel gives every process.
///
/// There are no accounts and no credentials in the kernel yet: every process
/// runs with full privileges, which is uid 0 and gid 0. Returning that is the
/// truth about this system rather than a placeholder — `0` is what `id(1)`,
/// `$UID` and the many programs that test "am I root?" will act on, and they
/// will act correctly, because everything here really does run as root.
///
/// When credentials arrive this constant is where the real id has to be read
/// from, and `setuid(2)`/`setgid(2)` become refusals rather than `ENOSYS`.
pub(super) const ROOT_ID: u32 = 0;

// The `sys_` prefix is not decoration: the native table defines a
// `pub mod getpid` of its own, and a glob import that collides with a locally
// defined item is silently shadowed by it. Distinct names keep the two tables'
// entry points from ever resolving to each other.
pub(crate) mod sys_getpid {
    use crate::syscall_handlers::Context;

    pub fn handle_context(_ctx: &Context) -> usize {
        super::process_id() as usize
    }
}

pub(crate) mod sys_gettid {
    use crate::syscall_handlers::Context;

    pub fn handle_context(_ctx: &Context) -> usize {
        super::thread_id() as usize
    }
}

pub(crate) mod sys_set_tid_address {
    use crate::syscall_handlers::Context;

    /// Stores `tidptr` as the word to clear at thread exit and returns the
    /// calling thread's id, which is what Linux returns here.
    ///
    /// The pointer is not validated: a word that is unreadable at exit simply
    /// never gets its wake, which is the same observable outcome as a caller
    /// that passed a bad pointer to `futex(2)` and never got woken.
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, tidptr, usize);
        crate::scheduler::current_thread()
            .lock()
            .set_clear_child_tid(tidptr);
        super::thread_id() as usize
    }
}

pub(crate) mod sys_getppid {
    use crate::syscall_handlers::Context;

    pub fn handle_context(_ctx: &Context) -> usize {
        super::parent_id() as usize
    }
}

pub(crate) mod sys_getuid {
    use crate::syscall_handlers::Context;

    pub fn handle_context(_ctx: &Context) -> usize {
        super::ROOT_ID as usize
    }
}

pub(crate) mod sys_geteuid {
    use crate::syscall_handlers::Context;

    /// Equal to `getuid` because nothing can change it yet; the pair exists
    /// separately so a program that tests the "setuid binary" bits does not
    /// conclude the kernel is lying when they agree.
    pub fn handle_context(_ctx: &Context) -> usize {
        super::ROOT_ID as usize
    }
}

pub(crate) mod sys_getgid {
    use crate::syscall_handlers::Context;

    pub fn handle_context(_ctx: &Context) -> usize {
        super::ROOT_ID as usize
    }
}

pub(crate) mod sys_getegid {
    use crate::syscall_handlers::Context;

    pub fn handle_context(_ctx: &Context) -> usize {
        super::ROOT_ID as usize
    }
}

pub(crate) mod sys_getgroups {
    use crate::{error, syscall_handlers::Context};

    /// `getgroups(size, list)`: this process belongs to no supplementary group.
    ///
    /// A zero `size` is the "how many are there?" form and must answer `0`; the
    /// other form asks for the list, and there is nothing to copy into it. A
    /// negative size is `EINVAL` as on Linux, and a list pointer with nowhere
    /// to write is `EFAULT` — both are the caller's bug, not a capability the
    /// kernel lacks, so neither is reported as `ENOSYS`.
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, size, i32);
        map_args!(ctx.args, 1, list, usize);
        if size < 0 {
            return error::code::EINVAL.to_errno() as usize;
        }
        if size > 0 && list == 0 {
            return error::code::EFAULT.to_errno() as usize;
        }
        0
    }
}

pub(crate) mod sys_set_robust_list {
    use crate::syscall_handlers::Context;

    /// Accepts the registration. `len` is not validated because nothing will
    /// ever read the list: validating a pointer the kernel does not use would
    /// only turn a harmless call into a spurious `EINVAL`.
    pub fn handle_context(_ctx: &Context) -> usize {
        0
    }
}
