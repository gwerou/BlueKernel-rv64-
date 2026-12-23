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

//! `exit(2)` and `exit_group(2)`.
//!
//! Both retire the calling thread and never return. They differ in what the
//! rest of the thread group does, which is the whole point of having two:
//!
//! * `exit` ends *this* thread. Its siblings keep running, and the process
//!   becomes a zombie only when the last one is gone — that is what
//!   `pthread_exit` in the last thread of a program looks like, and what a
//!   `main` that returned through a runtime's thread exit produces.
//! * `exit_group` records one status for the whole group and then ends *every*
//!   thread of it. The siblings that never call the syscall are stopped on
//!   their way back to user mode (`arch::riscv::trap::arm_after_user_arm`),
//!   which is the only place a thread that is already in the kernel can be
//!   stopped without touching its user context: a compute-bound sibling gets
//!   there on the next timer tick, one blocked in a syscall on that syscall's
//!   return. `commit_zombie` then commits that one status rather than the
//!   code or signal the last thread happened to die with
//!   ([`crate::process::exit_status`]).
//!
//! This is what a C runtime needs from `exit`: `return` from `main` calls
//! `exit`, and every thread of the process must go with it instead of being
//! left to run after the address space is gone.

use crate::syscall_handlers::Context;

#[inline]
fn report(marker: &str, code: i32) {
    // The status has no observer on this table yet (no `wait4`), so print it:
    // it is the only channel a boot payload has for reporting a result, and the
    // boot check asserts on it.
    //
    // A console record, not the early byte-at-a-time writer, and that is not
    // cosmetic: the group exit runs while a sibling on another hart is printing
    // its own `stopped with the group` line, and two unlocked writers on one
    // UART produce lines that belong to neither — the status the check counts
    // arrives truncated or not at all.
    let thread = crate::scheduler::current_thread_ref();
    crate::kprintln!(
        "[{}] thread 0x{:x} code 0x{:x}",
        marker,
        crate::thread::Thread::id(thread),
        code as u32
    );
}

#[inline]
pub fn do_exit(code: i32) -> ! {
    // The status has to be on the thread *before* it retires: the last thread of
    // a process commits that thread's `exit_code` to the zombie, and `wait4`
    // reads the status word from there. Without this line `exit(0x40)` and
    // `exit(0)` are the same to a parent — which is only observable now that
    // `wait4` exists, and was invisible while nothing could reap a process.
    crate::scheduler::current_thread_ref().set_exit_code(code as u32);
    report("exit", code);
    crate::scheduler::retire_me();
    unreachable!("retire_me() must not return to the exiting thread")
}

/// `exit_group` — record the group's status, then end this thread.
///
/// The other threads of the group notice the request at their next return to
/// user mode and retire themselves; the last one to go commits the status
/// recorded here to the zombie.
#[inline]
pub fn do_exit_group(code: i32) -> ! {
    // Outside a process there is no group to end, so this is just `exit`.
    if let Some(process) = crate::process::current_process() {
        let _ = process.request_group_exit(code as u32);
    }
    report("exit_group", code);
    crate::scheduler::retire_me();
    unreachable!("retire_me() must not return to the exiting thread")
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, code, i32);
    do_exit(code)
}

/// `exit_group`, as the table names it.
pub(crate) mod sys_exit_group {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, code, i32);
        super::do_exit_group(code)
    }
}
