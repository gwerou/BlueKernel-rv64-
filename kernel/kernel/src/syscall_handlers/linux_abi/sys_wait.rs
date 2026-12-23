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

//! `wait4(2)` — the other half of `fork`.
//!
//! A child that exits stays in the process table as a zombie so its status can
//! be read exactly once; until somebody waits for it, it is neither runnable nor
//! gone. On riscv64 there is no `__NR_waitpid`: the generic table kept only
//! `wait4`, and a C library's `waitpid` becomes this call with a null `rusage`.
//!
//! The implementation is the kernel's own `waitpid_impl`, already reachable from
//! the native table: it selects the children a `pid` argument names, reaps a
//! zombie and writes the POSIX status word, and otherwise sleeps on the caller
//! process's waiter queue rather than polling. Sharing it means the two tables
//! cannot disagree about what `WNOHANG` does or when a wake happens.

/// The size of `struct rusage` on riscv64: two `timeval`s (16 bytes each) and
/// fourteen counters of `long`.
const RUSAGE_SIZE: usize = 2 * 16 + 14 * 8;

/// `wait4(pid, status, options, rusage)`.
///
/// `rusage` is accepted and zeroed. The kernel keeps no per-thread accounting,
/// so every field is truthfully zero; refusing a non-null pointer would break
/// callers that always pass one, and leaving it untouched would hand them
/// whatever was in their buffer.
///
/// # Errors
/// - [`crate::error::code::ECHILD`] — no child matches `pid`.
/// - [`crate::error::code::EINVAL`] — an option this table does not implement
///   (`WUNTRACED`, `WCONTINUED`, unknown bits).
/// - [`crate::error::code::EINTR`] — a signal arrived while waiting.
/// - [`crate::error::code::EPERM`] — the caller has no process.
pub(crate) fn do_wait4(pid: i32, status: usize, options: i32, rusage: usize) -> isize {
    if rusage != 0 {
        // Hand the caller a descriptor instead of an address: `copy_to_user`
        // walks its page table rather than dereferencing a user pointer.
        #[cfg(all(user_mode, target_arch = "riscv64"))]
        {
            let root = match crate::mm::user_access::current_root() {
                Ok(root) => root,
                Err(e) => return e.to_errno() as isize,
            };
            let zeros = [0u8; RUSAGE_SIZE];
            if let Err(e) = crate::mm::user_access::copy_to_user(root, rusage, &zeros) {
                return e.to_errno() as isize;
            }
        }
        #[cfg(not(all(user_mode, target_arch = "riscv64")))]
        {
            let _ = rusage;
            return crate::error::code::ENOSYS.to_errno() as isize;
        }
    }
    crate::syscall_handlers::waitpid_impl(pid, status as *mut i32, options) as isize
}

pub(crate) mod sys_wait4 {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, pid, i32);
        map_args!(ctx.args, 1, status, usize);
        map_args!(ctx.args, 2, options, i32);
        map_args!(ctx.args, 3, rusage, usize);
        super::do_wait4(pid, status, options, rusage) as usize
    }
}
