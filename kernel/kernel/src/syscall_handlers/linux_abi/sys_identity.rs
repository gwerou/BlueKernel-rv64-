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

//! `getpid(2)`, `gettid(2)`, `set_tid_address(2)` and `set_robust_list(2)`.
//!
//! A C runtime issues these from its startup code, before `main`, and keeps the
//! answers: `getpid` caches the process id, `gettid` names the thread in its
//! self-description, `set_tid_address` registers the word to clear when the
//! thread dies and `set_robust_list` registers the futex list pthread walks to
//! repair a mutex whose owner died. The kernel already holds the two numbers the
//! first pair asks for, so answering `ENOSYS` — what the table did while it held
//! only the file and memory calls — was throwing away state it had.
//!
//! Two of the four take a pointer the kernel cannot honour yet, and both are
//! accepted rather than refused:
//!
//! * Clearing the `set_tid_address` word is a `futex(2)` wake, and this kernel
//!   has no futex. The pointer is dropped, so a joiner waiting on that word
//!   sees a wait that never completes. That is a missing guarantee, not a
//!   failure of the call: the thread still dies, and everything that does not
//!   join on the word behaves the same.
//! * `set_robust_list` registers the repair list for robust mutexes. Without
//!   robust-futex support there is nothing to walk, so the registration
//!   succeeds and changes nothing; a dead owner loses the mutex repair, which
//!   is again a guarantee the kernel does not claim.
//!
//! Both would be `ENOSYS` under a strict reading, but `ENOSYS` is worse for the
//! caller: pthreads takes its "no kernel support" fallback on *every* lock
//! operation for the life of the process, while `0` costs only the recovery
//! path on a thread that dies holding a lock.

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

// The `sys_` prefix is not decoration: the native table defines a
// `pub mod getpid` of its own, and a glob import that collides with a locally
// defined item is silently shadowed by it. Distinct names keep the two tables'
// entry points from ever resolving to each other.
pub(super) mod sys_getpid {
    use crate::syscall_handlers::Context;

    pub fn handle_context(_ctx: &Context) -> usize {
        super::process_id() as usize
    }
}

pub(super) mod sys_gettid {
    use crate::syscall_handlers::Context;

    pub fn handle_context(_ctx: &Context) -> usize {
        super::thread_id() as usize
    }
}

pub(super) mod sys_set_tid_address {
    use crate::syscall_handlers::Context;

    /// Returns the calling thread's id, which is what Linux returns here; the
    /// registered pointer is not stored (see the module comment).
    pub fn handle_context(_ctx: &Context) -> usize {
        super::thread_id() as usize
    }
}

pub(super) mod sys_set_robust_list {
    use crate::syscall_handlers::Context;

    /// Accepts the registration. `len` is not validated because nothing will
    /// ever read the list: validating a pointer the kernel does not use would
    /// only turn a harmless call into a spurious `EINVAL`.
    pub fn handle_context(_ctx: &Context) -> usize {
        0
    }
}
