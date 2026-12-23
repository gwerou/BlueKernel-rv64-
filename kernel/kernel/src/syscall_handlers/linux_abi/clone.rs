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

//! `clone(2)` — the call behind `pthread_create`.
//!
//! `pthread_mutex_lock` was given a real futex in the previous change; a mutex
//! still needs a second thread to contend with, and until now this ABI had no
//! way to make one. `clone` is one syscall with two lives: `CLONE_VM` makes a
//! thread that shares the caller's address space, and without it the call is
//! `fork(2)`. Only the first is implemented here.
//!
//! A thread is not a fresh entry point. The child resumes **the instruction
//! after the `ecall`** with the parent's registers, its own stack, and `a0 = 0`
//! — that is the whole contract a libc's `clone` wrapper relies on, because the
//! wrapper has already put the function and its argument in callee-saved
//! registers before trapping. So the handler reads the parent's live trap frame
//! and hands a copy of it to the new thread, the same frame `fork` copies; the
//! only differences are the stack pointer and the return value.
//!
//! The `CLONE_*` flags this kernel cannot honour are refused rather than
//! ignored, because each of them changes what the caller may assume:
//!
//! * `CLONE_VFORK` suspends the parent until the child execs or exits. Nothing
//!   here would suspend it, so the caller would run on and free memory the
//!   child is still using — `ENOSYS`.
//! * The namespace flags (`CLONE_NEW*`) ask for a new mount/pid/net/... view.
//!   There is one namespace, so a call that received one would see the whole
//!   system — `EINVAL`.
//! * A clone without `CLONE_VM` is a process clone, i.e. `fork(2)`. There is no
//!   `__NR_fork` on riscv64 — the generic table gave it up and every C library
//!   builds `fork` out of this call — so a table that refuses it cannot start a
//!   second process at all. The child resumes at the same continuation the
//!   parent returns to, on a copy of the parent's stack, with `a0 = 0`; it does
//!   not start at a caller-supplied function, which is why `stack` has to be
//!   zero here ([`decode_fork`]). Only the process-wide resources are copied
//!   rather than shared, so a clone that asks to *share* the descriptor table
//!   or the working directory is refused instead of being given a private copy
//!   it did not ask for.
//!
//! The flags that *are* accepted (`CLONE_VM`, `CLONE_FS`, `CLONE_FILES`,
//! `CLONE_SIGHAND`, `CLONE_THREAD`, `CLONE_SYSVSEM`) all describe sharing this
//! kernel already has: a thread belongs to one process, and a process owns one
//! address space, one descriptor table and one signal disposition. Accepting
//! them is not approximating anything.

use crate::{error, mm::user_access};

/// Share the address space: the flag that makes this a thread.
const CLONE_VM: u64 = 0x0000_0100;
/// The low byte of `clone`'s flags is the signal sent to the parent when the
/// child dies. `fork(2)` passes `SIGCHLD` there.
const CSIGNAL: u64 = 0x0000_00ff;
/// `SIGCHLD`, the only exit signal this kernel reports.
const SIGCHLD: u64 = 17;
/// Make the child a sibling of the caller instead of its child.
const CLONE_PARENT: u64 = 0x0000_8000;
/// Share the working directory.
const CLONE_FS: u64 = 0x0000_0200;
/// Share the descriptor table.
const CLONE_FILES: u64 = 0x0000_0400;
/// Share signal handlers.
const CLONE_SIGHAND: u64 = 0x0000_0800;
/// Suspend the parent until the child execs or exits.
const CLONE_VFORK: u64 = 0x0000_4000;
/// Put the child in the caller's thread group.
const CLONE_THREAD: u64 = 0x0001_0000;
/// Share `semundo` state; meaningless with one `sysv` set per thread group.
const CLONE_SYSVSEM: u64 = 0x0004_0000;
/// Install `tls` as the child's thread pointer.
const CLONE_SETTLS: u64 = 0x0008_0000;
/// Store the child's tid at `parent_tid`.
const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
/// Zero the word at `child_tid` and wake it when the child dies.
const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
/// Store the child's tid at `child_tid`.
const CLONE_CHILD_SETTID: u64 = 0x0100_0000;

/// The sharing flags, which this kernel satisfies by construction.
const SHARING: u64 =
    CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SYSVSEM;

/// The tid/thread-pointer flags, which are carried out explicitly.
const ADDRESSING: u64 =
    CLONE_SETTLS | CLONE_PARENT_SETTID | CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID;

/// Every `CLONE_NEW*` bit: a new namespace view this kernel does not have.
const NAMESPACES: u64 = 0x0200_0000  // NEWCGROUP
    | 0x0400_0000                     // NEWUTS
    | 0x0800_0000                     // NEWIPC
    | 0x1000_0000                     // NEWUSER
    | 0x2000_0000                     // NEWPID
    | 0x4000_0000                     // NEWNET
    | 0x8000_0000; // NEWIO

/// What the call asks for.
///
/// A `clone` is one number with two shapes, and they are not variations of each
/// other: one makes a thread inside the caller's process, the other makes a new
/// process. Deciding which is the whole job of [`decode`]; the two branches
/// below share nothing but the return convention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    /// A thread sharing the caller's address space.
    Thread(Request),
    /// A second process with copies of the caller's memory, descriptors and
    /// working directory: `fork(2)`.
    Process,
}

/// What the flags ask for, once the two refusal classes are out of the way.
///
/// Only the target with a user address space reads the fields back; elsewhere
/// the decoded request is dropped, and the flags were still validated.
#[cfg_attr(not(all(user_mode, target_arch = "riscv64")), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Request {
    /// Where the child's stack pointer starts.
    stack: usize,
    /// `CLONE_SETTLS`'s thread pointer, if it was given.
    tls: Option<usize>,
    /// Where to store the child's tid in the caller's address space.
    parent_tid: Option<usize>,
    /// The word to publish the tid at and clear on death.
    child_tid: Option<usize>,
    /// Whether that word must be cleared when the child dies.
    clear_child_tid: bool,
}

/// Decide what the call asks for, or why it cannot be answered.
///
/// Decoding is pure: no caller state is read, so a malformed request is refused
/// the same way whether or not there is a user space behind it, and the whole
/// table is testable without a scheduler.
///
/// # Errors
/// - [`error::code::EINVAL`] — a namespace flag, a missing `CLONE_VM`/
///   `CLONE_THREAD`, a misaligned or absent child stack, or a flag this table
///   does not know.
/// - [`error::code::ENOSYS`] — `CLONE_VFORK`.
fn decode(
    flags: u64,
    stack: usize,
    parent_tid: usize,
    child_tid: usize,
    tls: usize,
) -> Result<Target, isize> {
    if flags & NAMESPACES != 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    if flags & CLONE_VFORK != 0 {
        // A caller that asked to be suspended and was not would free memory the
        // child is still using; refuse rather than run it differently.
        return Err(error::code::ENOSYS.to_errno() as isize);
    }
    if flags & CLONE_VM == 0 {
        // No shared address space: this is `fork(2)`, a second process.
        return decode_fork(flags, stack);
    }
    if flags & CLONE_THREAD == 0 {
        // A thread outside the caller's thread group would need its own pid and
        // its own signal disposition; there is one process per thread group
        // here, so this is a different call, not a cheaper one.
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    if flags & !(SHARING | ADDRESSING) != 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    if stack == 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    // RISC-V asks for a 16-byte aligned stack; the trap-return frame restores
    // `sp` verbatim, so a misaligned one would break every ABI guarantee the
    // libc's own prologue relies on the moment it spills a 128-bit value.
    if stack & 0xf != 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    // The tid words are 32-bit, so a misaligned one is as unusable as a
    // misaligned futex word.
    for word in [parent_tid, child_tid] {
        if word != 0 && word & 3 != 0 {
            return Err(error::code::EINVAL.to_errno() as isize);
        }
    }
    // A flag that names a word to write needs a word to write. Address zero is
    // not in any user mapping here, and taking it as "no word" would answer a
    // request the caller did not make.
    if flags & CLONE_PARENT_SETTID != 0 && parent_tid == 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    if flags & (CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID) != 0 && child_tid == 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    Ok(Target::Thread(Request {
        stack,
        tls: (flags & CLONE_SETTLS != 0).then_some(tls),
        parent_tid: (flags & CLONE_PARENT_SETTID != 0).then_some(parent_tid),
        child_tid: (flags & (CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID) != 0).then_some(child_tid),
        clear_child_tid: flags & CLONE_CHILD_CLEARTID != 0,
    }))
}

/// Decide whether a clone without `CLONE_VM` is a `fork` this kernel can honour.
///
/// The child of a `fork` is a copy: it resumes at the parent's continuation
/// with the parent's registers and its own copy of the memory, so every flag
/// that would make it *share* something would have to be carried out, and every
/// flag that would move it onto a new stack would make it start somewhere the
/// parent did not ask it to start. Neither is a detail a program can survive
/// being wrong about, so each is refused rather than approximated.
///
/// # Errors
/// - [`error::code::EINVAL`] — `CLONE_THREAD`/`CLONE_SIGHAND` (a thread must
///   share the address space), `CLONE_FS`/`CLONE_FILES` (a fork copies them),
///   `CLONE_PARENT` (the child would be a sibling), the stack/tls/tid flags (a
///   fork keeps the parent's stack and returns through this frame), a non-zero
///   `stack`, an exit signal other than `SIGCHLD`, or a flag this table does
///   not know.
fn decode_fork(flags: u64, stack: usize) -> Result<Target, isize> {
    // A thread in the caller's group has to share the address space; Linux says
    // so too (`CLONE_SIGHAND` without `CLONE_VM` is `EINVAL` there).
    if flags & (CLONE_THREAD | CLONE_SIGHAND) != 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    // These ask for sharing this branch deliberately does not do: `Process::fork`
    // hands the child a *copy* of the descriptor table and of the filesystem
    // environment. Answering with a copy would leave a program that meant to
    // share them writing to a descriptor its sibling cannot see.
    if flags & (CLONE_FS | CLONE_FILES) != 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    // The child would be reparented to the caller's parent, which would leave
    // the caller unable to `wait4` for it.
    if flags & CLONE_PARENT != 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    // A new stack, a thread pointer or a tid word are all "start somewhere
    // else" instructions, and a fork starts at the parent's continuation on the
    // parent's stack.
    if flags & ADDRESSING != 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    if flags & !CSIGNAL != 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    // Linux ignores `stack` without `CLONE_VM`; taking a non-zero one as
    // "ignored" would silently run the child on the parent's stack while the
    // caller believed it had given it a fresh one.
    if stack != 0 {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    // The low byte names the signal the parent gets when the child dies. This
    // kernel reports `SIGCHLD`; a caller waiting for anything else would wait
    // forever, so a different request is refused.
    let signal = flags & CSIGNAL;
    if signal != 0 && signal != SIGCHLD {
        return Err(error::code::EINVAL.to_errno() as isize);
    }
    Ok(Target::Process)
}

/// Publish a tid word into the caller's address space.
///
/// # Errors
/// - [`error::code::EFAULT`] — the word is not in user-writable memory.
#[cfg(all(user_mode, target_arch = "riscv64"))]
fn publish(root: usize, addr: usize, tid: u32) -> Result<(), error::Error> {
    user_access::copy_to_user(root, addr, &tid.to_ne_bytes())
}

/// `clone(flags, stack, parent_tid, child_tid, tls)`.
///
/// # Errors
/// - Everything [`decode`] refuses.
/// - [`error::code::EPERM`] — the caller has no process (`fork` included: a
///   kernel thread has no address space to copy).
/// - [`error::code::EAGAIN`] — the process refused another thread, or the
///   child could not be queued.
/// - [`error::code::ENOMEM`] — `fork` could not duplicate the address space.
pub(crate) fn do_clone(
    flags: u64,
    stack: usize,
    parent_tid: usize,
    child_tid: usize,
    tls: usize,
) -> isize {
    // The flags are decoded before the architecture is considered: a malformed
    // request is `EINVAL` on every target, and only a well-formed one that this
    // target cannot honour is `ENOSYS`.
    let request = match decode(flags, stack, parent_tid, child_tid, tls) {
        Ok(Target::Thread(request)) => request,
        Ok(Target::Process) => {
            // A process clone is `fork`, which this kernel already implements
            // for the native table: the child process gets a duplicated
            // address space (COW), a copied descriptor table and its own
            // `FsEnv`. Reusing it keeps one implementation of "duplicate this
            // process" instead of two that would drift apart.
            #[cfg(all(user_mode, target_arch = "riscv64"))]
            {
                return crate::syscall_handlers::fork_impl() as isize;
            }
            #[cfg(not(all(user_mode, target_arch = "riscv64")))]
            {
                return error::code::ENOSYS.to_errno() as isize;
            }
        }
        Err(errno) => return errno,
    };
    // Nothing below needs an address space beyond the caller's own: the tid
    // words are written through `copy_to_user`, which walks the page table
    // instead of dereferencing them.
    #[cfg(not(all(user_mode, target_arch = "riscv64")))]
    {
        let _ = request;
        error::code::ENOSYS.to_errno() as isize
    }
    #[cfg(all(user_mode, target_arch = "riscv64"))]
    {
        use crate::{
            arch::Context as ArchContext, process::current_process, scheduler, thread,
            thread::Builder,
        };

        let Some(process) = current_process() else {
            return error::code::EPERM.to_errno() as isize;
        };
        let current = scheduler::current_thread_ref();
        if current.kind() != thread::ThreadKind::User {
            return error::code::EPERM.to_errno() as isize;
        }
        let root = match user_access::current_root() {
            Ok(root) => root,
            Err(e) => return e.to_errno() as isize,
        };

        // The parent's syscall-return frame is the outermost U-mode trap frame,
        // already advanced past the `ecall`: the child resumes there. Not
        // `saved_sp()` — a running thread clears that and only republishes it
        // when switched out.
        let parent_ctx = current.initial_context_ptr();
        // SAFETY: `parent_ctx` points at the live, aligned outer trap frame of
        // the current user thread, and this syscall cannot return until the copy
        // is complete. We only read it.
        let mut child_ctx: ArchContext = unsafe { core::ptr::read(parent_ctx) };
        // The child's visible difference from the parent is the return value of
        // its own `ecall`: zero means "I am the child", to every libc there is.
        child_ctx.a0 = 0;
        // `mscratch` carries the user stack pointer through the trap-return
        // swap; this is the one register a thread clone exists to change.
        child_ctx.mscratch = request.stack;
        if let Some(tls) = request.tls {
            child_ctx.tp = tls;
        }

        // Build with a provisional entry so the thread allocates its kernel
        // stack and its initial frame, then overwrite that frame with the
        // cloned state before publishing the thread to the scheduler.
        let child_thread = Builder::new(thread::Entry::User {
            pc: child_ctx.mepc,
            sp: request.stack,
            arg: 0,
        })
        .build();
        let tid = child_thread.lock().tid();
        {
            let mut w = child_thread.lock();
            let dst = w.initial_context_ptr();
            // SAFETY: the new thread has not been published or queued yet, so
            // its initial frame is exclusively owned by this builder guard.
            unsafe { core::ptr::write(dst, child_ctx) };
            if request.clear_child_tid {
                w.set_clear_child_tid(child_tid);
            }
        }
        debug_assert!(tid as u64 <= u32::MAX as u64);

        // Publish the tid before the child can run: `CLONE_CHILD_SETTID` is
        // written by the child in Linux, and the observable value is the same,
        // but doing it here means the caller never sees the word unwritten once
        // the thread is runnable.
        for addr in [request.parent_tid, request.child_tid]
            .into_iter()
            .flatten()
        {
            if let Err(e) = publish(root, addr, tid as u32) {
                let mut t = child_thread.clone();
                thread::GlobalQueueVisitor::remove(&mut t);
                return e.to_errno() as isize;
            }
        }

        // Attach to the loader application group (if any) so the application's
        // lifetime counts this thread, exactly as `CreateThread` does.
        #[cfg(loader_backend)]
        let group = crate::loader::application::for_thread(scheduler::current_thread_id());
        #[cfg(loader_backend)]
        if let Some(group) = &group
            && group.attach(child_thread.clone()).is_err()
        {
            let mut t = child_thread.clone();
            thread::GlobalQueueVisitor::remove(&mut t);
            return error::code::EAGAIN.to_errno() as isize;
        }
        #[cfg(loader_backend)]
        let group_weak = group.as_ref().map(alloc::sync::Arc::downgrade);
        #[cfg(not(loader_backend))]
        let group_weak: Option<alloc::sync::Arc<()>> = None;

        let handle = thread::Thread::id(&child_thread);
        #[cfg(loader_backend)]
        let cleanup = move || {
            if let Some(group) = group_weak.and_then(|g| g.upgrade()) {
                group.finish(handle);
            }
        };
        #[cfg(not(loader_backend))]
        let cleanup = move || {
            let _ = handle;
        };
        let slot = match thread::DeferredCleanup::new(cleanup) {
            Ok(slot) => slot,
            Err(_) => {
                let mut t = child_thread.clone();
                thread::GlobalQueueVisitor::remove(&mut t);
                #[cfg(loader_backend)]
                if let Some(group) = &group {
                    group.finish(handle);
                }
                return error::code::ENOMEM.to_errno() as isize;
            }
        };
        child_thread.lock().set_deferred_cleanup(slot);

        if !process.add_thread(child_thread.clone()) {
            let mut t = child_thread.clone();
            thread::GlobalQueueVisitor::remove(&mut t);
            #[cfg(loader_backend)]
            if let Some(group) = &group {
                group.finish(handle);
            }
            // The thread still owns its deferred cleanup; run it here rather
            // than leak the registration.
            let pending = t.lock().take_cleanup();
            drop(t);
            if let Some(thread::Cleanup::Deferred(slot)) = pending {
                slot.run();
            }
            return error::code::EAGAIN.to_errno() as isize;
        }
        if scheduler::queue_ready_thread(thread::IDLE, child_thread).is_err() {
            // Already attached to the process; the group and the process learn
            // about the failure from the retirement that follows.
            return error::code::EAGAIN.to_errno() as isize;
        }
        tid as isize
    }
}

pub(crate) mod sys_clone {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, flags, usize);
        map_args!(ctx.args, 1, stack, usize);
        map_args!(ctx.args, 2, parent_tid, usize);
        map_args!(ctx.args, 3, child_tid, usize);
        map_args!(ctx.args, 4, tls, usize);
        super::do_clone(flags as u64, stack, parent_tid, child_tid, tls) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    /// The thread-shaped answer, so the flag tests below can read fields.
    fn decode_thread(
        flags: u64,
        stack: usize,
        parent_tid: usize,
        child_tid: usize,
        tls: usize,
    ) -> Result<Request, isize> {
        match decode(flags, stack, parent_tid, child_tid, tls)? {
            Target::Thread(request) => Ok(request),
            Target::Process => panic!("expected a thread clone"),
        }
    }

    /// `pthread_create`'s flags on this ABI: share everything, join on the
    /// child's tid word.
    const THREAD: u64 = SHARING | CLONE_PARENT_SETTID | CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID;

    #[test]
    fn a_thread_request_decodes() {
        let request = decode_thread(THREAD, 0x1_0000, 0x2000, 0x2004, 0).expect("thread clone");
        assert_eq!(request.stack, 0x1_0000);
        assert_eq!(request.parent_tid, Some(0x2000));
        assert_eq!(request.child_tid, Some(0x2004));
        assert!(request.clear_child_tid);
        assert_eq!(request.tls, None);
    }

    #[test]
    fn the_thread_pointer_is_carried_only_when_asked_for() {
        let request =
            decode_thread(SHARING | CLONE_SETTLS, 0x1_0000, 0, 0, 0x3000).expect("tls clone");
        assert_eq!(request.tls, Some(0x3000));
        let plain = decode_thread(SHARING, 0x1_0000, 0, 0, 0x3000).expect("no tls");
        assert_eq!(plain.tls, None);
    }

    #[test]
    fn a_tid_flag_needs_a_word_to_write() {
        // Address zero is not a user word here; a caller that named it asked
        // for something this call cannot carry out.
        let no_parent = decode_thread(THREAD, 0x1_0000, 0, 0x2004, 0).err();
        let no_child = decode_thread(THREAD, 0x1_0000, 0x2000, 0, 0).err();
        assert_eq!(no_parent, Some(error::code::EINVAL.to_errno() as isize));
        assert_eq!(no_child, Some(error::code::EINVAL.to_errno() as isize));
    }

    #[test]
    fn a_clone_without_clone_vm_is_a_fork() {
        // What every C library's `fork` passes: the exit signal, nothing else.
        assert_eq!(decode(SIGCHLD, 0, 0, 0, 0), Ok(Target::Process));
        // A zero exit signal is "no notification", which this kernel also
        // satisfies: it reports `SIGCHLD` and nothing else was asked for.
        assert_eq!(decode(0, 0, 0, 0, 0), Ok(Target::Process));
    }

    #[test]
    fn a_fork_cannot_be_asked_to_share_or_to_move_the_child() {
        let inv = Some(error::code::EINVAL.to_errno() as isize);
        // Sharing the descriptor table or the working directory: a fork copies
        // them, so a caller that meant to share would lose writes.
        assert_eq!(decode(SIGCHLD | CLONE_FILES, 0, 0, 0, 0).err(), inv);
        assert_eq!(decode(SIGCHLD | CLONE_FS, 0, 0, 0, 0).err(), inv);
        // A thread has to share the address space.
        assert_eq!(decode(SIGCHLD | CLONE_THREAD, 0, 0, 0, 0).err(), inv);
        assert_eq!(decode(SIGCHLD | CLONE_SIGHAND, 0, 0, 0, 0).err(), inv);
        // A stack, a thread pointer or a tid word all say "start elsewhere".
        assert_eq!(decode(SIGCHLD, 0x1_0000, 0, 0, 0).err(), inv);
        assert_eq!(decode(SIGCHLD | CLONE_SETTLS, 0, 0, 0, 0x3000).err(), inv);
        assert_eq!(
            decode(SIGCHLD | CLONE_CHILD_SETTID, 0, 0, 0x2000, 0).err(),
            inv
        );
        // The child would be the caller's sibling, which nobody could wait for.
        assert_eq!(decode(SIGCHLD | CLONE_PARENT, 0, 0, 0, 0).err(), inv);
        // This kernel reports `SIGCHLD`; a parent waiting for `SIGUSR1` would
        // wait forever.
        assert_eq!(decode(10, 0, 0, 0, 0).err(), inv);
        // A flag this table does not know, in a fork as much as in a thread.
        assert_eq!(decode(SIGCHLD | 0x1000, 0, 0, 0, 0).err(), inv);
    }

    #[test]
    fn vfork_is_refused_instead_of_run_unsuspended() {
        assert_eq!(
            decode_thread(SHARING | CLONE_VFORK, 0x1_0000, 0, 0, 0),
            Err(error::code::ENOSYS.to_errno() as isize)
        );
    }

    #[test]
    fn namespaces_and_unknown_flags_are_invalid() {
        // `CLONE_NEWPID`: there is one namespace, so a call that "received" one
        // would see the whole system.
        assert_eq!(
            decode_thread(SHARING | 0x2000_0000, 0x1_0000, 0, 0, 0),
            Err(error::code::EINVAL.to_errno() as isize)
        );
        // `CLONE_PIDFD` (0x1000): a flag this table does not know. Ignoring it
        // would hand back weaker semantics than the caller asked for.
        assert_eq!(
            decode_thread(THREAD | 0x1000, 0x1_0000, 0, 0, 0),
            Err(error::code::EINVAL.to_errno() as isize)
        );
    }

    #[test]
    fn a_thread_needs_a_thread_group_and_a_stack() {
        // Without `CLONE_THREAD` the child would need its own pid and signal
        // disposition; that is a different call.
        assert_eq!(
            decode_thread(SHARING & !CLONE_THREAD, 0x1_0000, 0, 0, 0),
            Err(error::code::EINVAL.to_errno() as isize)
        );
        // The trap-return path restores `sp` verbatim: no stack, or a
        // misaligned one, and every libc prologue misbehaves.
        assert_eq!(
            decode_thread(THREAD, 0, 0, 0, 0),
            Err(error::code::EINVAL.to_errno() as isize)
        );
        assert_eq!(
            decode_thread(THREAD, 0x1_0008, 0, 0, 0),
            Err(error::code::EINVAL.to_errno() as isize)
        );
        // The tid words are 32-bit and have to be addressable as such.
        assert_eq!(
            decode_thread(THREAD, 0x1_0000, 0x2002, 0, 0),
            Err(error::code::EINVAL.to_errno() as isize)
        );
    }
}
