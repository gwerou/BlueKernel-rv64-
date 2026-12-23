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

//! `execve(2)` — replace the calling process's image with a program on a
//! filesystem.
//!
//! The loader pipeline already existed for the native table: it resolves
//! `PT_INTERP`, maps the image into a fresh address space, builds the ELF
//! startup frame (`argc`/`argv`/`envp`/auxv), swaps the address space and
//! rewrites the caller's trap frame so the return goes to the new entry point.
//! What was missing was the number: no Linux-ABI program could reach it, so
//! `fork` could only ever produce a second copy of *this* program.
//!
//! # What this table cannot do yet
//!
//! The commit step rewrites **one** trap frame — the caller's — and drops the
//! old address space. A sibling thread would keep running on a page table that
//! no longer owns its mappings. Linux kills the siblings instead; this kernel
//! has no way to interrupt a thread that is already in the kernel here, so a
//! caller with more than one thread is refused with `EINVAL` rather than left
//! to corrupt the sibling. A single-threaded process — which is everything this
//! ABI can start today — is unaffected.

/// `execve(path, argv, envp)`.
///
/// # Errors
/// - Everything the shared loader path reports: `ENOENT` for a missing program,
///   `EACCES`, `ENOEXEC` for a file that is not a loadable ELF, `ENOMEM`.
/// - [`crate::error::code::EINVAL`] — the caller has more than one thread.
/// - [`crate::error::code::EPERM`] — the caller has no process, or is not a
///   user thread.
pub(crate) fn do_execve(path: usize, argv: usize, envp: usize) -> isize {
    #[cfg(not(all(user_mode, target_arch = "riscv64")))]
    {
        let _ = (path, argv, envp);
        crate::error::code::ENOSYS.to_errno() as isize
    }
    #[cfg(all(user_mode, target_arch = "riscv64"))]
    {
        use core::ffi::c_char;

        // The commit replaces one address space and one trap frame. With a
        // sibling thread there is a second frame still returning into the old
        // one, and nothing here could stop it.
        if let Some(process) = crate::process::current_process()
            && process.thread_count() != 1
        {
            return crate::error::code::EINVAL.to_errno() as isize;
        }
        // The native table's implementation, unchanged: it stages the path,
        // `argv` and `envp` out of user memory through the caller's page table
        // and commits the swap through the same arch hook the shell uses.
        crate::syscall_handlers::execve_impl(
            path as *const c_char,
            argv as *const *const c_char,
            envp as *const *const c_char,
        ) as isize
    }
}

pub(crate) mod sys_execve {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, path, usize);
        map_args!(ctx.args, 1, argv, usize);
        map_args!(ctx.args, 2, envp, usize);
        super::do_execve(path, argv, envp) as usize
    }
}
