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

//! User-memory staging for the native syscall table on RV64.
//!
//! The native handlers were written for kernel threads: their `*const`/`*mut`
//! arguments are dereferenced directly, which is correct when the caller and
//! the kernel share one address space. RV64 runs the kernel in M-mode, where
//! `satp` does not apply to a kernel load or store, so the same dereference
//! from a syscall made by a U-mode thread touches untranslated physical memory
//! and faults. Every native handler whose argument is a **user** pointer
//! therefore has to copy through the page walk ([`crate::mm::user_access`])
//! and hand the VFS or the allocator a kernel buffer.
//!
//! [`dispatch`] runs in front of the regular table. A [`ThreadKind::User`]
//! caller is answered here for the calls that stage, and declined with `None`
//! for every other number, which then takes the regular handler unchanged.
//! Kernel threads (including the kernel-app builds of the shell) never enter
//! the staged arm, so their fast path is untouched.
//!
//! The user heap lives in the caller's own address space as well. `AllocMem`
//! cannot hand out a kernel allocator block: U-mode cannot name that address.
//! It reserves an anonymous VMA instead, which the user store-fault path and
//! this file both back with zeroed frames on demand.

use super::{vfs_syscalls, Context, Stat, StatFs};
use crate::{
    arch::page::PageEntry,
    error,
    mm::{
        address_space::AddressSpace, kernel_phys_to_virt, paging::mapper::translate_root,
        user_access, MemFlags,
    },
    scheduler,
    sync::atomic_wait as futex,
    thread::ThreadKind,
    time::Tick,
};
use alloc::sync::Arc;
use blueos_header::{
    syscalls::NR,
    thread::{SpawnArgs, UserThreadStart},
    PollFd,
};
use core::{
    alloc::Layout,
    ffi::c_ulong,
    mem::{offset_of, size_of},
    sync::atomic::AtomicUsize,
};
use libc::{c_char, c_int, c_long, c_void, mode_t, size_t, timespec};

/// Page granularity: the unit `AddressSpace` lays mappings down in.
const PAGE: usize = 4096;
/// Bytes of user memory staged per transfer for buffer syscalls.
const STAGE: usize = 256;
/// Longest path a staged string syscall accepts, terminator included.
const PATH_MAX: usize = 256;
/// How many times a user-heap placement retries after losing its hole to a
/// sibling thread between the scan and the reservation.
const PLACE_ATTEMPTS: usize = 8;
/// A user-heap VMA: readable and writable from U-mode, backed on first touch.
fn heap_flags() -> MemFlags {
    MemFlags::READ | MemFlags::WRITE | MemFlags::ANONYMOUS
}

/// Answer `ctx` for a user thread, or return `None` to run the table's own
/// handler.
pub(super) fn dispatch(ctx: &Context) -> Option<usize> {
    if scheduler::current_thread_ref().kind() != ThreadKind::User {
        return None;
    }
    let a = &ctx.args;
    let nr = ctx.nr;
    let ret: c_long = match nr {
        n if n == NR::AllocMem as usize => heap_alloc(a[0], a[1], a[2]),
        n if n == NR::FreeMem as usize => heap_free(a[0]),
        n if n == NR::ReallocMem as usize => heap_realloc(a[0], a[1], a[2], a[3]),
        n if n == NR::Write as usize => {
            let root = current_root()?;
            do_write(root, a[0] as c_int, a[1], a[2])
        }
        n if n == NR::Read as usize => {
            let root = current_root()?;
            do_read(root, a[0] as c_int, a[1], a[2] as size_t)
        }
        n if n == NR::Pread as usize => {
            let root = current_root()?;
            do_pread(root, a[0] as c_int, a[1], a[2] as size_t, a[3] as i64)
        }
        n if n == NR::Pwrite as usize => {
            let root = current_root()?;
            do_pwrite(root, a[0] as c_int, a[1], a[2] as size_t, a[3] as i64)
        }
        n if n == NR::Pipe2 as usize => {
            let root = current_root()?;
            do_pipe2(root, a[0], a[1] as c_int)
        }
        n if n == NR::Open as usize => {
            let root = current_root()?;
            do_open(root, a[0], a[1] as c_int, a[2] as mode_t)
        }
        n if n == NR::Stat as usize => {
            let root = current_root()?;
            do_stat(root, a[0], a[1])
        }
        n if n == NR::FStat as usize => {
            let root = current_root()?;
            do_fstat(root, a[0] as c_int, a[1])
        }
        n if n == NR::Statfs as usize => {
            let root = current_root()?;
            do_statfs(root, a[0], a[1])
        }
        n if n == NR::FStatfs as usize => {
            let root = current_root()?;
            do_fstatfs(root, a[0] as c_int, a[1])
        }
        n if n == NR::Mkdir as usize => {
            let root = current_root()?;
            do_mkdir(root, a[0], a[1] as mode_t)
        }
        n if n == NR::Rmdir as usize => {
            let root = current_root()?;
            do_path_call(root, a[0], vfs_syscalls::rmdir)
        }
        n if n == NR::Unlink as usize => {
            let root = current_root()?;
            do_path_call(root, a[0], vfs_syscalls::unlink)
        }
        n if n == NR::Chdir as usize => {
            let root = current_root()?;
            do_path_call(root, a[0], vfs_syscalls::chdir)
        }
        n if n == NR::Umount as usize => {
            let root = current_root()?;
            do_path_call(root, a[0], vfs_syscalls::umount)
        }
        n if n == NR::Link as usize => {
            let root = current_root()?;
            do_pair(root, a[0], a[1], vfs_syscalls::link)
        }
        n if n == NR::Rename as usize => {
            let root = current_root()?;
            do_pair(root, a[0], a[1], vfs_syscalls::rename)
        }
        n if n == NR::Symlink as usize => {
            let root = current_root()?;
            do_pair(root, a[0], a[1], vfs_syscalls::symlink)
        }
        n if n == NR::Readlink as usize => {
            let root = current_root()?;
            do_readlink(root, a[0], a[1], a[2] as size_t)
        }
        n if n == NR::Mount as usize => {
            let root = current_root()?;
            do_mount(root, a[0], a[1], a[2], a[3] as c_ulong)
        }
        n if n == NR::GetDents as usize => {
            let root = current_root()?;
            do_getdents(root, a[0] as c_int, a[1], a[2])
        }
        n if n == NR::Getcwd as usize => {
            let root = current_root()?;
            do_getcwd(root, a[0], a[1] as size_t)
        }
        n if n == NR::Ioctl as usize => {
            let root = current_root()?;
            do_ioctl(root, a[0] as c_int, a[1] as c_ulong, a[2])
        }
        n if n == NR::AtomicWait as usize => {
            let root = current_root()?;
            do_atomic_wait(root, a[0], a[1], a[2])
        }
        n if n == NR::AtomicWake as usize => {
            let root = current_root()?;
            do_atomic_wake(root, a[0], a[1])
        }
        n if n == NR::ClockGetTime as usize => {
            let root = current_root()?;
            do_clock_gettime(root, a[0] as c_int, a[1])
        }
        n if n == NR::ClockSetTime as usize => {
            let root = current_root()?;
            do_clock_settime(root, a[0] as c_int, a[1])
        }
        n if n == NR::ClockNanoSleep as usize => {
            let root = current_root()?;
            do_clock_nanosleep(root, a[0] as c_int, a[1] as c_int, a[2], a[3])
        }
        n if n == NR::TimerCreate as usize => {
            let root = current_root()?;
            do_timer_create(root, a[0] as c_int, a[1], a[2])
        }
        n if n == NR::TimerGetTime as usize => {
            let root = current_root()?;
            do_timer_gettime(root, a[0] as c_int, a[1])
        }
        n if n == NR::TimerSetTime as usize => {
            let root = current_root()?;
            do_timer_settime(root, a[0] as c_int, a[1] as c_int, a[2], a[3])
        }
        n if n == NR::RtSigAction as usize => {
            let root = current_root()?;
            do_sigaction(root, a[0] as c_int, a[1], a[2])
        }
        n if n == NR::SigAltStack as usize => {
            let root = current_root()?;
            do_sigaltstack(root, a[0], a[1])
        }
        n if n == NR::RtSigPending as usize => {
            let root = current_root()?;
            do_sigpending(root, a[0])
        }
        n if n == NR::RtSigProcmask as usize => {
            let root = current_root()?;
            do_sigprocmask(root, a[0] as c_int, a[1], a[2])
        }
        n if n == NR::RtSigQueueInfo as usize => {
            let root = current_root()?;
            do_sigqueueinfo(root, a[0] as c_int, a[1] as c_int, a[2])
        }
        n if n == NR::RtSigSuspend as usize => {
            let root = current_root()?;
            do_sigsuspend(root, a[0])
        }
        n if n == NR::RtSigTimedWait as usize => {
            let root = current_root()?;
            do_sigtimedwait(root, a[0], a[1], a[2])
        }
        // `CreateThread` is handled below by `create_thread_user`, which
        // stages the user `SpawnArgs` and enters U-mode through the thread
        // trampoline instead of calling user hooks from the kernel.
        n if n == NR::MqOpen as usize => {
            let root = current_root()?;
            do_mq_open(root, a[0], a[1] as c_int, a[2] as mode_t, a[3])
        }
        n if n == NR::MqUnlink as usize => {
            let root = current_root()?;
            do_mq_unlink(root, a[0])
        }
        n if n == NR::MqTimedSend as usize => {
            let root = current_root()?;
            do_mq_timedsend(root, a[0] as c_int, a[1], a[2] as size_t, a[3] as u32, a[4])
        }
        n if n == NR::MqTimedReceive as usize => {
            let root = current_root()?;
            do_mq_timedreceive(root, a[0] as c_int, a[1], a[2] as size_t, a[3], a[4])
        }
        n if n == NR::MqGetSetAttr as usize => {
            let root = current_root()?;
            do_mq_getsetattr(root, a[0] as c_int, a[1], a[2])
        }
        n if n == NR::CreateThread as usize => {
            let root = current_root()?;
            create_thread_user(root, a[0])
        }
        n if n == NR::Poll as usize => {
            let root = current_root()?;
            poll_user(root, a[0], a[1], a[2] as isize as c_int)
        }
        n if n == NR::Sysconf as usize => super::posix_limits::sysconf(a[0] as c_int),
        n if n == NR::GetRlimit as usize => {
            let root = current_root()?;
            out_struct::<libc::rlimit>(root, a[1], |b| {
                super::posix_limits::getrlimit(a[0] as c_int, b)
            })
        }
        n if n == NR::SetRlimit as usize => {
            let root = current_root()?;
            do_setrlimit(root, a[0] as c_int, a[1])
        }
        _ => return None,
    };
    Some(ret as usize)
}

/// `poll(2)` for a U-mode caller: stage the descriptor array into kernel
/// memory, run the shared readiness loop, and copy `revents` back.
fn poll_user(root: usize, fds_ptr: usize, nfds: usize, timeout_ms: c_int) -> c_long {
    if nfds > super::POLL_MAX_NFDS {
        return -(libc::EINVAL as c_long);
    }
    if nfds != 0 && fds_ptr == 0 {
        return -(libc::EFAULT as c_long);
    }
    let mut fds = [PollFd::default(); super::POLL_MAX_NFDS];
    let bytes = nfds * size_of::<PollFd>();
    let raw = unsafe { core::slice::from_raw_parts_mut(fds.as_mut_ptr() as *mut u8, bytes) };
    if let Err(e) = user_access::copy_from_user(root, raw, fds_ptr) {
        return neg(e);
    }
    let ready = super::poll_slice(&mut fds[..nfds], timeout_ms);
    if ready < 0 {
        return ready;
    }
    let raw = unsafe { core::slice::from_raw_parts_mut(fds.as_mut_ptr() as *mut u8, bytes) };
    if let Err(e) = user_access::copy_to_user(root, fds_ptr, raw) {
        return neg(e);
    }
    ready
}

/// Extra user stack reserved for the U-mode exit trampoline. The cleanup
/// callback frees the thread's own stack, so it must not run there.
const USER_EXIT_STACK_SIZE: usize = 16 * 1024;

fn read_usize(bytes: &[u8], offset: usize) -> usize {
    let mut word = [0u8; size_of::<usize>()];
    word.copy_from_slice(&bytes[offset..offset + size_of::<usize>()]);
    usize::from_ne_bytes(word)
}

/// Kernel-side `CreateThread` for a U-mode caller.
///
/// The hooks in `SpawnArgs` (`spawn_hook`, `entry`, `cleanup`) are user
/// function pointers, so the kernel stages the arguments onto the new thread's
/// user stack and starts it at the user-supplied `trampoline`. That trampoline
/// runs the hooks in U-mode. `ExitThread` from the new thread is redirected
/// once to the same trampoline's exit arm on a separate stack, so `cleanup`
/// can release the thread storage without freeing the stack it is running on.
fn create_thread_user(root: usize, spawn_args_ptr: usize) -> c_long {
    if spawn_args_ptr == 0 {
        return -(libc::EFAULT as c_long);
    }
    let mut raw = [0u8; size_of::<SpawnArgs>()];
    if let Err(e) = user_access::copy_from_user(root, &mut raw, spawn_args_ptr) {
        return neg(e);
    }
    let stack_start = read_usize(&raw, offset_of!(SpawnArgs, stack_start));
    let stack_size = read_usize(&raw, offset_of!(SpawnArgs, stack_size));
    let entry = read_usize(&raw, offset_of!(SpawnArgs, entry));
    let arg = read_usize(&raw, offset_of!(SpawnArgs, arg));
    let cleanup = read_usize(&raw, offset_of!(SpawnArgs, cleanup));
    let trampoline = read_usize(&raw, offset_of!(SpawnArgs, trampoline));
    if stack_start == 0
        || stack_size < size_of::<UserThreadStart>()
        || entry == 0
        || trampoline == 0
    {
        return -(libc::EINVAL as c_long);
    }
    let Some(stack_top) = stack_start.checked_add(stack_size) else {
        return -(libc::EINVAL as c_long);
    };
    let Some(descriptor_va) = stack_top
        .checked_sub(size_of::<UserThreadStart>())
        .map(|v| v & !15usize)
    else {
        return -(libc::EINVAL as c_long);
    };
    if descriptor_va < stack_start {
        return -(libc::EINVAL as c_long);
    }
    let Some((process, space)) = scheduler::current_thread_ref()
        .process()
        .map(|p| (p.clone(), p.address_space().clone()))
    else {
        return -(libc::EPERM as c_long);
    };

    // Reserve the separate exit stack before creating the thread so failure
    // needs no rollback.
    let exit_stack = if cleanup != 0 {
        match reserve_block(&space, USER_EXIT_STACK_SIZE, PAGE) {
            Ok(start) => Some(start),
            Err(e) => return e,
        }
    } else {
        None
    };
    let mut t =
        crate::thread::Builder::user_start(trampoline, descriptor_va, descriptor_va).build();
    let handle = crate::thread::Thread::id(&t);
    let tid = t.tid();
    {
        let mut w = t.lock();
        if let Some(start) = exit_stack {
            w.set_user_exit(trampoline, cleanup, arg, start + USER_EXIT_STACK_SIZE);
        }
    }
    let mut descriptor = [0u8; size_of::<UserThreadStart>()];
    descriptor[..size_of::<SpawnArgs>()].copy_from_slice(&raw);
    descriptor
        [offset_of!(UserThreadStart, tid)..offset_of!(UserThreadStart, tid) + size_of::<usize>()]
        .copy_from_slice(&tid.to_ne_bytes());
    if let Err(e) = user_access::copy_to_user(root, descriptor_va, &descriptor) {
        crate::thread::GlobalQueueVisitor::remove(&mut t);
        if let Some(start) = exit_stack {
            abandon(&space, start, USER_EXIT_STACK_SIZE);
        }
        return neg(e);
    }

    // Attach to the loader application group (if any) and install the
    // retirement callback that releases the exit stack before publishing the
    // thread as runnable.
    #[cfg(loader_backend)]
    let group = crate::loader::application::for_thread(scheduler::current_thread_id());
    #[cfg(loader_backend)]
    if let Some(group) = &group
        && group.attach(t.clone()).is_err()
    {
        crate::thread::GlobalQueueVisitor::remove(&mut t);
        if let Some(start) = exit_stack {
            abandon(&space, start, USER_EXIT_STACK_SIZE);
        }
        return -(libc::EAGAIN as c_long);
    }
    #[cfg(loader_backend)]
    let group_weak = group.as_ref().map(Arc::downgrade);
    #[cfg(not(loader_backend))]
    let group_weak: Option<Arc<()>> = None;

    let space_for_cleanup = space.clone();
    let release = move || {
        if let Some(start) = exit_stack
            && space_for_cleanup
                .release_range(start, USER_EXIT_STACK_SIZE)
                .is_err()
        {
            log::warn!(
                "user thread exit: failed to release stack [0x{:x}, +0x{:x})",
                start,
                USER_EXIT_STACK_SIZE
            );
        }
        #[cfg(loader_backend)]
        if let Some(group) = group_weak.and_then(|g| g.upgrade()) {
            group.finish(handle);
        }
    };
    let cleanup_slot = match crate::thread::DeferredCleanup::new(release) {
        Ok(slot) => slot,
        Err(_) => {
            crate::thread::GlobalQueueVisitor::remove(&mut t);
            #[cfg(loader_backend)]
            if let Some(group) = &group {
                group.finish(handle);
            }
            if let Some(start) = exit_stack {
                abandon(&space, start, USER_EXIT_STACK_SIZE);
            }
            return -(libc::ENOMEM as c_long);
        }
    };
    t.lock().set_deferred_cleanup(cleanup_slot);
    if !process.add_thread(t.clone()) {
        crate::thread::GlobalQueueVisitor::remove(&mut t);
        #[cfg(loader_backend)]
        if let Some(group) = &group {
            group.finish(handle);
        }
        // `t` still owns its deferred cleanup; running it drops the exit
        // stack. Take it and execute it on this thread rather than leaking.
        let cleanup = t.lock().take_cleanup();
        drop(t);
        if let Some(crate::thread::Cleanup::Deferred(slot)) = cleanup {
            slot.run();
        }
        return -(libc::EAGAIN as c_long);
    }
    if scheduler::queue_ready_thread(crate::thread::IDLE, t).is_err() {
        // Thread already attached; remove it and let the group/process see
        // the failure. This path is unexpected; report EAGAIN.
        return -(libc::EAGAIN as c_long);
    }
    tid as c_long
}

/// Root table of the calling thread's process. `None` means the caller is not
/// attached to an address space after all, and the regular table should run.
fn current_root() -> Option<usize> {
    user_access::current_root().ok()
}

/// The calling thread's address space together with its root table.
fn current_space() -> Option<(Arc<AddressSpace>, usize)> {
    let process = scheduler::current_thread_ref().process()?;
    let space = process.address_space().clone();
    let root = space.root_address().into_raw();
    Some((space, root))
}

fn neg(e: error::Error) -> c_long {
    e.to_errno() as c_long
}

/// Give back a reservation that was never published to user code. Best effort:
/// there is no caller to report a walk-back failure to.
fn abandon(space: &AddressSpace, start: usize, len: usize) {
    if space.release_range(start, len).is_err() {
        log::warn!("user heap: failed to release [0x{:x}, +0x{:x})", start, len);
    }
}

/// Round a byte count up to whole pages; a zero-byte request still gets one.
fn page_round(len: usize) -> Option<usize> {
    len.max(1).checked_add(PAGE - 1).map(|n| n & !(PAGE - 1))
}

// ---------------------------------------------------------------- user heap

/// Reserve an anonymous user VMA of `size` bytes aligned to `align` and return
/// its base VA.
///
/// Placement scans for a hole and then reserves it under a separate lock
/// acquisition, so a sibling thread can take the hole in between; `EEXIST` on
/// an automatic placement therefore means "look again".
fn reserve_block(space: &AddressSpace, size: usize, align: usize) -> Result<usize, c_long> {
    let len = page_round(size).ok_or(-(libc::ENOMEM as c_long))?;
    // A power-of-two `align` below the page size is satisfied by any page, and
    // `find_free_range` wants an aligned multiple of the page size.
    let align = align.max(PAGE);
    for _ in 0..PLACE_ATTEMPTS {
        let Some(start) = space.find_free_range(len, align) else {
            return Err(-(libc::ENOMEM as c_long));
        };
        let Some(end) = start.checked_add(len) else {
            return Err(-(libc::ENOMEM as c_long));
        };
        match space.reserve(start, end, heap_flags()) {
            Ok(_) => return Ok(start),
            Err(e) if e == error::code::EEXIST => continue,
            Err(e) => return Err(neg(e)),
        }
    }
    Err(-(libc::ENOMEM as c_long))
}

/// `AllocMem`: reserve pages of the caller's own address space, so the pointer
/// written back is one U-mode can name. The pages are absent until first
/// touch; `demand_zero_page` backs each with a zeroed frame then.
fn heap_alloc(out: usize, size: usize, align: usize) -> c_long {
    if out == 0 || out & (size_of::<usize>() - 1) != 0 {
        return -1;
    }
    if Layout::from_size_align(size, align).is_err() {
        return -1;
    }
    let Some((space, root)) = current_space() else {
        return -1;
    };
    let start = match reserve_block(&space, size, align) {
        Ok(start) => start,
        Err(e) => return e,
    };
    if let Err(e) = user_access::copy_to_user(root, out, &start.to_ne_bytes()) {
        // Nothing was handed out yet: take the reservation back.
        abandon(&space, start, page_round(size).unwrap_or(PAGE));
        return neg(e);
    }
    0
}

/// `FreeMem`: drop the VMA the pointer names, returning its frames to the
/// buddy pool. Only the base of a block is accepted, as for the kernel
/// allocator.
fn heap_free(ptr: usize) -> c_long {
    if ptr == 0 {
        return 0;
    }
    let Some((space, _)) = current_space() else {
        return -1;
    };
    let Some(vma) = space.find_containing(ptr) else {
        return -1;
    };
    if vma.start() != ptr {
        return -1;
    }
    match space.release_range(vma.start(), vma.len()) {
        Ok(()) => 0,
        Err(e) => neg(e),
    }
}

/// `ReallocMem`. The old block's VMA carries its page-rounded length, so the
/// usable prefix is known without a size argument: reserve a new block, copy
/// the prefix, release the old one. `size == 0` frees the old block and hands
/// back NULL, as `realloc` specifies; a NULL `old` allocates.
fn heap_realloc(out: usize, old: usize, size: usize, align: usize) -> c_long {
    if out == 0 || out & (size_of::<usize>() - 1) != 0 {
        return -1;
    }
    if Layout::from_size_align(size, align).is_err() {
        return -1;
    }
    if old == 0 {
        return heap_alloc(out, size, align);
    }
    let Some((space, root)) = current_space() else {
        return -1;
    };
    let Some(vma) = space.find_containing(old) else {
        return -1;
    };
    if vma.start() != old {
        return -1;
    }
    if size == 0 {
        if let Err(e) = space.release_range(vma.start(), vma.len()) {
            return neg(e);
        }
        return match user_access::copy_to_user(root, out, &0usize.to_ne_bytes()) {
            Ok(()) => 0,
            Err(e) => neg(e),
        };
    }
    let old_len = vma.len();
    let copy_len = old_len.min(size);
    // Allocate first: a failed reservation must leave `old` untouched.
    let new = match reserve_block(&space, size, align) {
        Ok(start) => start,
        Err(e) => return e,
    };
    let new_len = page_round(size).unwrap_or(PAGE);
    if let Err(e) = copy_user_bytes(&space, root, old, new, copy_len) {
        abandon(&space, new, new_len);
        return neg(e);
    }
    if let Err(e) = space.release_range(vma.start(), old_len) {
        abandon(&space, new, new_len);
        return neg(e);
    }
    if let Err(e) = user_access::copy_to_user(root, out, &new.to_ne_bytes()) {
        abandon(&space, new, new_len);
        return neg(e);
    }
    0
}

/// Copy `len` bytes between two user ranges of one address space.
///
/// `copy_from_user`/`copy_to_user` require a present leaf; the new block's
/// pages are absent until touched, and the old block's pages may be absent too
/// when the caller only wrote the first few bytes it grew past. Both ends are
/// therefore faulted in through [`AddressSpace::demand_page`] first — the same
/// path a U-mode touch takes.
fn copy_user_bytes(
    space: &AddressSpace,
    root: usize,
    src: usize,
    dst: usize,
    len: usize,
) -> Result<(), error::Error> {
    fault_in(space, root, src, len)?;
    fault_in(space, root, dst, len)?;
    let mut stage = [0u8; STAGE];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(STAGE);
        user_access::copy_from_user(root, &mut stage[..n], src + done)?;
        user_access::copy_to_user(root, dst + done, &stage[..n])?;
        done += n;
    }
    Ok(())
}

/// Bring every page of `[va, va + len)` into the page table: an absent page
/// inside an anonymous VMA is backed with a zeroed frame, any other absent
/// page is a bad pointer.
fn fault_in(space: &AddressSpace, root: usize, va: usize, len: usize) -> Result<(), error::Error> {
    let end = va.checked_add(len).ok_or(error::code::EFAULT)?;
    let mut page = va & !(PAGE - 1);
    while page < end {
        if translate_root::<PageEntry>(root, page).is_none() {
            let Some(vma) = space.find_containing(page) else {
                return Err(error::code::EFAULT);
            };
            if !vma.flags().contains(MemFlags::ANONYMOUS) || !space.demand_page(page, vma) {
                return Err(error::code::EFAULT);
            }
        }
        page += PAGE;
    }
    Ok(())
}

// ------------------------------------------------------------ path staging

/// Copy a NUL-terminated user string into `buf` and return it as a C string.
fn stage_path(
    root: usize,
    ptr: usize,
    buf: &mut [u8; PATH_MAX],
) -> Result<*const c_char, error::Error> {
    let len = user_access::copy_string_from_user(root, buf, ptr)?;
    buf[len] = 0;
    Ok(buf.as_ptr() as *const c_char)
}

/// A syscall with one path argument and no output.
fn do_path_call(root: usize, path: usize, call: fn(*const c_char) -> c_int) -> c_long {
    let mut buf = [0u8; PATH_MAX];
    let path = match stage_path(root, path, &mut buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    call(path) as c_long
}

/// A syscall with two path arguments.
fn do_pair(
    root: usize,
    oldpath: usize,
    newpath: usize,
    call: fn(*const c_char, *const c_char) -> c_int,
) -> c_long {
    let mut old_buf = [0u8; PATH_MAX];
    let mut new_buf = [0u8; PATH_MAX];
    let old = match stage_path(root, oldpath, &mut old_buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    let new = match stage_path(root, newpath, &mut new_buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    call(old, new) as c_long
}

fn do_open(root: usize, path: usize, flags: c_int, mode: mode_t) -> c_long {
    let mut buf = [0u8; PATH_MAX];
    let path = match stage_path(root, path, &mut buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    vfs_syscalls::open(path, flags, mode) as c_long
}

fn do_mkdir(root: usize, path: usize, mode: mode_t) -> c_long {
    let mut buf = [0u8; PATH_MAX];
    let path = match stage_path(root, path, &mut buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    vfs_syscalls::mkdir(path, mode) as c_long
}

/// `mount` carries three paths; its `_data` argument is ignored by the VFS and
/// is never staged.
fn do_mount(root: usize, source: usize, target: usize, fstype: usize, flags: c_ulong) -> c_long {
    let mut source_buf = [0u8; PATH_MAX];
    let mut target_buf = [0u8; PATH_MAX];
    let mut fstype_buf = [0u8; PATH_MAX];
    let source = match stage_path(root, source, &mut source_buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    let target = match stage_path(root, target, &mut target_buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    let fstype = match stage_path(root, fstype, &mut fstype_buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    vfs_syscalls::mount(source, target, fstype, flags, core::ptr::null()) as c_long
}

// ---------------------------------------------------------- buffer staging

/// `write`: stage into a kernel buffer in `STAGE`-sized pieces. A short write
/// is returned as is, so the caller's `write_all` loop owns the remainder.
fn do_write(root: usize, fd: c_int, buf: usize, size: usize) -> c_long {
    if size == 0 {
        return 0;
    }
    let count = size.min(STAGE);
    let mut stage = [0u8; STAGE];
    if let Err(e) = user_access::copy_from_user(root, &mut stage[..count], buf) {
        return neg(e);
    }
    vfs_syscalls::write(fd, stage.as_ptr(), count) as c_long
}

/// `read`: read into a kernel buffer, then copy out what the VFS produced.
fn do_read(root: usize, fd: c_int, buf: usize, size: size_t) -> c_long {
    if size == 0 {
        return 0;
    }
    let count = size.min(STAGE);
    let mut stage = [0u8; STAGE];
    let got = vfs_syscalls::read(fd, stage.as_mut_ptr(), count) as c_long;
    if got <= 0 {
        return got;
    }
    let got = (got as usize).min(count);
    if let Err(e) = user_access::copy_to_user(root, buf, &stage[..got]) {
        return neg(e);
    }
    got as c_long
}

/// `pread`: position the VFS read through a kernel stage, then copy the bytes
/// out. Like `do_read`, a single call moves at most [`STAGE`] bytes.
fn do_pread(root: usize, fd: c_int, buf: usize, size: usize, offset: i64) -> c_long {
    if size == 0 {
        return 0;
    }
    if offset < 0 {
        return -(libc::EINVAL as c_long);
    }
    let count = size.min(STAGE);
    let mut stage = [0u8; STAGE];
    let got = vfs_syscalls::pread(fd, stage.as_mut_ptr(), count, offset) as c_long;
    if got <= 0 {
        return got;
    }
    let got = (got as usize).min(count);
    if let Err(e) = user_access::copy_to_user(root, buf, &stage[..got]) {
        return neg(e);
    }
    got as c_long
}

/// `pwrite`: copy at most [`STAGE`] bytes from user memory into a kernel stage
/// and hand that to the positional write at `offset`.
fn do_pwrite(root: usize, fd: c_int, buf: usize, size: usize, offset: i64) -> c_long {
    if size == 0 {
        return 0;
    }
    if offset < 0 {
        return -(libc::EINVAL as c_long);
    }
    let count = size.min(STAGE);
    let mut stage = [0u8; STAGE];
    if let Err(e) = user_access::copy_from_user(root, &mut stage[..count], buf) {
        return neg(e);
    }
    vfs_syscalls::pwrite(fd, stage.as_ptr(), count, offset) as c_long
}

/// `pipe2`: let the VFS install both descriptors, then copy the pair out to
/// the user `fds` array. If the copy-out fails the pair is closed again so a
/// bad user pointer cannot leak descriptors.
fn do_pipe2(root: usize, fds: usize, flags: c_int) -> c_long {
    if fds == 0 {
        return -(libc::EFAULT as c_long);
    }
    let mut pair = [-1 as c_int; 2];
    let ret = vfs_syscalls::pipe2(pair.as_mut_ptr(), flags) as c_long;
    if ret != 0 {
        return ret;
    }
    let bytes =
        unsafe { core::slice::from_raw_parts(pair.as_ptr().cast::<u8>(), size_of::<[c_int; 2]>()) };
    if let Err(e) = user_access::copy_to_user(root, fds, bytes) {
        for fd in pair {
            let _ = vfs_syscalls::close(fd);
        }
        return neg(e);
    }
    0
}

/// `readlink`: stage the path in, read into a kernel buffer, copy the target
/// bytes back out to the user buffer (truncated to `min(size, STAGE)`).
fn do_readlink(root: usize, path: usize, buf: usize, size: size_t) -> c_long {
    if size == 0 {
        return -(libc::EINVAL as c_long);
    }
    let mut path_buf = [0u8; PATH_MAX];
    let path = match stage_path(root, path, &mut path_buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    let count = size.min(STAGE);
    let mut stage = [0u8; STAGE];
    let ret = vfs_syscalls::readlink(path, stage.as_mut_ptr(), count) as c_long;
    if ret <= 0 {
        return ret;
    }
    let got = (ret as usize).min(count);
    if let Err(e) = user_access::copy_to_user(root, buf, &stage[..got]) {
        return neg(e);
    }
    got as c_long
}

fn do_getdents(root: usize, fd: c_int, buf: usize, size: usize) -> c_long {
    let count = size.min(STAGE);
    if count == 0 {
        return 0;
    }
    let mut stage = [0u8; STAGE];
    let ret = vfs_syscalls::getdents(fd, stage.as_mut_ptr(), count) as c_long;
    if ret <= 0 {
        return ret;
    }
    let written = (ret as usize).min(count);
    if let Err(e) = user_access::copy_to_user(root, buf, &stage[..written]) {
        return neg(e);
    }
    ret
}

/// `getcwd`: the VFS writes the path and its terminator into a kernel buffer.
fn do_getcwd(root: usize, buf: usize, size: size_t) -> c_long {
    if buf == 0 || size == 0 {
        return -(libc::EINVAL as c_long);
    }
    let cap = size.min(PATH_MAX);
    let mut stage = [0u8; PATH_MAX];
    let ret = vfs_syscalls::getcwd(stage.as_mut_ptr() as *mut c_char, cap) as c_long;
    if ret < 0 {
        return ret;
    }
    // `getcwd` returns the path length without the terminator and writes the
    // terminator itself.
    let len = (ret as usize).min(cap - 1) + 1;
    if let Err(e) = user_access::copy_to_user(root, buf, &stage[..len]) {
        return neg(e);
    }
    ret
}

/// Fill a kernel-side `T`, then copy what the call wrote to the caller.
///
/// `T` is one of the plain C result structs (`Stat`, `Statfs`); zeroed bytes
/// are a valid starting value, and a failed call leaves the caller's buffer
/// untouched, as the native handler did.
fn out_struct<T>(root: usize, out: usize, call: impl FnOnce(*mut T) -> c_int) -> c_long {
    let mut stage = core::mem::MaybeUninit::<T>::zeroed();
    let ret = call(stage.as_mut_ptr());
    if ret != 0 {
        return ret as c_long;
    }
    // SAFETY: the call succeeded, so it initialized the whole `T`; `T` holds
    // no pointers and no padding invariants.
    let bytes = unsafe { core::slice::from_raw_parts(stage.as_ptr() as *const u8, size_of::<T>()) };
    match user_access::copy_to_user(root, out, bytes) {
        Ok(()) => 0,
        Err(e) => neg(e),
    }
}

fn do_stat(root: usize, path: usize, out: usize) -> c_long {
    let mut buf = [0u8; PATH_MAX];
    let path = match stage_path(root, path, &mut buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    out_struct::<Stat>(root, out, |b| vfs_syscalls::stat(path, b))
}

/// `setrlimit(2)` with the user `struct rlimit` staged into kernel memory, so
/// the limit check never dereferences a user address directly.
fn do_setrlimit(root: usize, resource: c_int, value: usize) -> c_long {
    let mut staged = core::mem::MaybeUninit::<libc::rlimit>::zeroed();
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(staged.as_mut_ptr().cast::<u8>(), size_of::<libc::rlimit>())
    };
    if let Err(e) = copy_in_raw(root, value, bytes) {
        return e;
    }
    // SAFETY: `copy_in_raw` filled every byte of `staged` on success.
    super::posix_limits::setrlimit(resource, unsafe { staged.assume_init_ref() }) as c_long
}

fn do_fstat(root: usize, fd: c_int, out: usize) -> c_long {
    out_struct::<Stat>(root, out, |b| vfs_syscalls::fstat(fd, b))
}

fn do_statfs(root: usize, path: usize, out: usize) -> c_long {
    let mut buf = [0u8; PATH_MAX];
    let path = match stage_path(root, path, &mut buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    out_struct::<StatFs>(root, out, |b| vfs_syscalls::statfs(path, b))
}

fn do_fstatfs(root: usize, fd: c_int, out: usize) -> c_long {
    out_struct::<StatFs>(root, out, |b| vfs_syscalls::fstatfs(fd, b))
}

/// `ioctl`: the termios and fbdev requests take a struct, so those are
/// staged; every other request is forwarded with the argument untouched, as
/// the Linux ABI entry does.
fn do_ioctl(root: usize, fd: c_int, request: c_ulong, arg: usize) -> c_long {
    use crate::devices::tty::termios::Termios;

    /// Get the current terminal settings into the argument.
    const TCGETS: u32 = 0x5401;
    /// Set the terminal settings from the argument.
    const TCSETS: u32 = 0x5402;
    /// As [`TCSETS`], after the output queue drains.
    const TCSETSW: u32 = 0x5403;
    /// As [`TCSETSW`], also discarding queued input.
    const TCSETSF: u32 = 0x5404;
    /// Words in the stage buffer: `Termios` is 36 bytes, rounded to keep the
    /// struct's four-byte alignment.
    const STAGE_WORDS: usize = 10;

    let cmd = request as u32;
    // fbdev structs go through their own stage; the driver must never see a
    // user address on RV64.
    if super::fb_ioctl::is_framebuffer_request(cmd) {
        return super::fb_ioctl::dispatch(root, fd, request, arg) as c_long;
    }
    if !matches!(cmd, TCGETS | TCSETS | TCSETSW | TCSETSF) {
        return vfs_syscalls::ioctl(fd, request, arg as *mut c_void) as c_long;
    }
    if arg == 0 {
        return -(libc::EINVAL as c_long);
    }
    let mut stage = [0u32; STAGE_WORDS];
    // SAFETY: the word array is valid for writes of its own size, and the
    // driver only ever sees `size_of::<Termios>()` bytes of it.
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(stage.as_mut_ptr() as *mut u8, size_of::<Termios>())
    };
    if cmd != TCGETS
        && let Err(e) = user_access::copy_from_user(root, bytes, arg)
    {
        return neg(e);
    }
    let ret = vfs_syscalls::ioctl(fd, request, stage.as_mut_ptr().cast()) as c_long;
    if ret != 0 {
        return ret;
    }
    if cmd == TCGETS
        && let Err(e) = user_access::copy_to_user(root, arg, bytes)
    {
        return neg(e);
    }
    0
}

// ------------------------------------------------------------- futex staging

/// The kernel's view of an aligned user word, through the page walk.
fn user_word(root: usize, va: usize) -> Option<&'static AtomicUsize> {
    if va & (size_of::<usize>() - 1) != 0 {
        return None;
    }
    let (phys, flags) = translate_root::<PageEntry>(root, va)?;
    if !flags.contains(MemFlags::READ | MemFlags::USER) {
        return None;
    }
    let kaddr = kernel_phys_to_virt(phys).into_raw() as *const AtomicUsize;
    // SAFETY: the leaf is user-readable, so the word is mapped, and the
    // page offset is preserved by the translation.
    Some(unsafe { &*kaddr })
}

/// `AtomicWait`: the futex word and the optional timeout both come from the
/// caller's address space.
fn do_atomic_wait(root: usize, addr: usize, val: usize, timeout: usize) -> c_long {
    if addr == 0 {
        return -1;
    }
    let Some(atom) = user_word(root, addr) else {
        return -(libc::EFAULT as c_long);
    };
    let timeout = if timeout == 0 {
        Tick::MAX
    } else {
        let mut ts = core::mem::MaybeUninit::<timespec>::zeroed();
        // SAFETY: a plain C struct; every byte of it is copied from the caller.
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(ts.as_mut_ptr() as *mut u8, size_of::<timespec>())
        };
        if let Err(e) = user_access::copy_from_user(root, bytes, timeout) {
            return neg(e);
        }
        // SAFETY: `zeroed` plus a complete copy initializes every field.
        let ts = unsafe { ts.assume_init() };
        // Low 32 bits: valid ns fit, and pre-LP64 std leaves padding in the
        // upper half of the widened field.
        let tv_nsec = ts.tv_nsec as i32 as i64;
        Tick::from_millis((ts.tv_sec * 1000 + tv_nsec / 1_000_000) as u64)
    };
    futex::atomic_wait(atom, val, timeout).map_or_else(|e| e.to_errno() as c_long, |_| 0)
}

/// `AtomicWake`: `count` is an in-out word in the caller's address space.
fn do_atomic_wake(root: usize, addr: usize, count: usize) -> c_long {
    if addr == 0 || count == 0 {
        return -1;
    }
    let Some(atom) = user_word(root, addr) else {
        return -(libc::EFAULT as c_long);
    };
    let mut raw = [0u8; size_of::<usize>()];
    if let Err(e) = user_access::copy_from_user(root, &mut raw, count) {
        return neg(e);
    }
    let how_many = usize::from_ne_bytes(raw);
    futex::atomic_wake(atom, how_many).map_or_else(
        |_| -1,
        |woken| match user_access::copy_to_user(root, count, &woken.to_ne_bytes()) {
            Ok(()) => 0,
            Err(e) => neg(e),
        },
    )
}

// ------------------------------------------------ time / timer / signal staging

fn copy_in_raw(root: usize, va: usize, dst: &mut [u8]) -> Result<(), c_long> {
    user_access::copy_from_user(root, dst, va).map_err(neg)
}

fn copy_out_raw(root: usize, va: usize, src: &[u8]) -> Result<(), c_long> {
    user_access::copy_to_user(root, va, src).map_err(neg)
}

// ------------------------------------------------------------- mqueue staging

/// Largest single mqueue message staged through user memory. The kernel queue
/// nodes are heap-backed; this bound keeps a user-supplied length from
/// producing an unbounded kernel allocation while covering normal POSIX
/// message sizes.
const MQ_STAGE_MAX: usize = 64 * 1024;

fn stage_timespec(root: usize, ptr: usize) -> Result<Option<timespec>, c_long> {
    if ptr == 0 {
        return Ok(None);
    }
    let mut ts = core::mem::MaybeUninit::<timespec>::zeroed();
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(ts.as_mut_ptr().cast::<u8>(), size_of::<timespec>())
    };
    copy_in_raw(root, ptr, bytes)?;
    // SAFETY: every byte was staged from user memory.
    Ok(Some(unsafe { ts.assume_init() }))
}

fn do_mq_open(root: usize, name: usize, oflag: c_int, mode: mode_t, attr: usize) -> c_long {
    let mut name_buf = [0u8; PATH_MAX];
    let name = match stage_path(root, name, &mut name_buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    let mut attr_buf = core::mem::MaybeUninit::<super::mq_attr>::zeroed();
    let attr_ptr = if attr == 0 {
        core::ptr::null()
    } else {
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(
                attr_buf.as_mut_ptr().cast::<u8>(),
                size_of::<super::mq_attr>(),
            )
        };
        if let Err(e) = copy_in_raw(root, attr, bytes) {
            return e;
        }
        attr_buf.as_ptr()
    };
    super::posix_mqueue::mq_open(name, oflag, mode, attr_ptr) as c_long
}

fn do_mq_unlink(root: usize, name: usize) -> c_long {
    let mut name_buf = [0u8; PATH_MAX];
    let name = match stage_path(root, name, &mut name_buf) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    super::posix_mqueue::mq_unlink(name) as c_long
}

fn do_mq_timedsend(
    root: usize,
    fd: c_int,
    msg_ptr: usize,
    msg_len: size_t,
    msg_prio: u32,
    timeout: usize,
) -> c_long {
    if msg_len == 0 {
        return -(libc::EINVAL as c_long);
    }
    if msg_len > MQ_STAGE_MAX {
        return -(libc::EMSGSIZE as c_long);
    }
    let mut msg = alloc::vec![0u8; msg_len];
    if let Err(e) = copy_in_raw(root, msg_ptr, &mut msg) {
        return e;
    }
    let ts = match stage_timespec(root, timeout) {
        Ok(ts) => ts,
        Err(e) => return e,
    };
    let timeout_ptr = match &ts {
        Some(ts) => ts as *const timespec,
        None => core::ptr::null(),
    };
    super::posix_mqueue::mq_timedsend(
        fd,
        msg.as_ptr() as *const c_char,
        msg_len,
        msg_prio,
        timeout_ptr,
    ) as c_long
}

fn do_mq_timedreceive(
    root: usize,
    fd: c_int,
    msg_ptr: usize,
    msg_len: size_t,
    msg_prio: usize,
    timeout: usize,
) -> c_long {
    if msg_len == 0 {
        return -(libc::EINVAL as c_long);
    }
    if msg_len > MQ_STAGE_MAX {
        return -(libc::EMSGSIZE as c_long);
    }
    let ts = match stage_timespec(root, timeout) {
        Ok(ts) => ts,
        Err(e) => return e,
    };
    let timeout_ptr = match &ts {
        Some(ts) => ts as *const timespec,
        None => core::ptr::null(),
    };
    let mut msg = alloc::vec![0u8; msg_len];
    let mut prio: u32 = 0;
    let prio_ptr = if msg_prio == 0 {
        core::ptr::null_mut()
    } else {
        &mut prio as *mut u32
    };
    let ret = super::posix_mqueue::mq_timedrecv(
        fd,
        msg.as_mut_ptr() as *mut c_char,
        msg_len,
        prio_ptr,
        timeout_ptr,
    ) as c_long;
    if ret < 0 {
        return ret;
    }
    let got = (ret as usize).min(msg_len);
    if let Err(e) = copy_out_raw(root, msg_ptr, &msg[..got]) {
        return e;
    }
    if msg_prio != 0 {
        let prio_bytes = prio.to_ne_bytes();
        if let Err(e) = copy_out_raw(root, msg_prio, &prio_bytes) {
            return e;
        }
    }
    ret
}

fn do_mq_getsetattr(root: usize, fd: c_int, new: usize, old: usize) -> c_long {
    let mut new_attr = core::mem::MaybeUninit::<super::mq_attr>::zeroed();
    let new_ptr = if new == 0 {
        core::ptr::null()
    } else {
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(
                new_attr.as_mut_ptr().cast::<u8>(),
                size_of::<super::mq_attr>(),
            )
        };
        if let Err(e) = copy_in_raw(root, new, bytes) {
            return e;
        }
        new_attr.as_ptr()
    };
    let mut old_attr = core::mem::MaybeUninit::<super::mq_attr>::zeroed();
    let old_ptr = if old == 0 {
        core::ptr::null_mut()
    } else {
        old_attr.as_mut_ptr()
    };
    let ret = super::posix_mqueue::mq_getsetattr(fd, new_ptr, old_ptr) as c_long;
    if ret == 0 && old != 0 {
        let bytes = unsafe {
            core::slice::from_raw_parts(old_attr.as_ptr().cast::<u8>(), size_of::<super::mq_attr>())
        };
        if let Err(e) = copy_out_raw(root, old, bytes) {
            return e;
        }
    }
    ret
}

fn do_clock_gettime(root: usize, clk_id: c_int, tp: usize) -> c_long {
    if tp == 0 {
        return -(libc::EINVAL as c_long);
    }
    let mut ts = core::mem::MaybeUninit::<timespec>::zeroed();
    let ret = super::posix_timers::clock_gettime(clk_id as libc::clockid_t, ts.as_mut_ptr());
    if ret == 0 {
        // SAFETY: `clock_gettime` initialized `ts`.
        let value = unsafe { ts.assume_init() };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&value as *const timespec).cast::<u8>(),
                size_of::<timespec>(),
            )
        };
        if let Err(e) = copy_out_raw(root, tp, bytes) {
            return e;
        }
    }
    ret as c_long
}

fn do_clock_settime(root: usize, clk_id: c_int, tp: usize) -> c_long {
    if tp == 0 {
        return -(libc::EINVAL as c_long);
    }
    let mut ts = core::mem::MaybeUninit::<timespec>::zeroed();
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(ts.as_mut_ptr().cast::<u8>(), size_of::<timespec>())
    };
    if let Err(e) = copy_in_raw(root, tp, bytes) {
        return e;
    }
    let ret = super::posix_timers::clock_settime(clk_id as libc::clockid_t, ts.as_ptr());
    ret as c_long
}

fn do_clock_nanosleep(
    root: usize,
    clk_id: c_int,
    flags: c_int,
    rqtp: usize,
    rmtp: usize,
) -> c_long {
    if rqtp == 0 {
        return -(libc::EINVAL as c_long);
    }
    let mut req = core::mem::MaybeUninit::<timespec>::zeroed();
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(req.as_mut_ptr().cast::<u8>(), size_of::<timespec>())
    };
    if let Err(e) = copy_in_raw(root, rqtp, bytes) {
        return e;
    }
    let mut rem = core::mem::MaybeUninit::<timespec>::zeroed();
    let rem_ptr = if rmtp == 0 {
        core::ptr::null_mut()
    } else {
        rem.as_mut_ptr()
    };
    let ret = super::posix_timers::clock_nanosleep(
        clk_id as libc::clockid_t,
        flags,
        req.as_ptr(),
        rem_ptr,
    );
    // POSIX also requires the remaining time on EINTR, where the signal
    // handler normally observes the request before restarting it.
    if (ret == 0 || ret == -(libc::EINTR as c_long)) && rmtp != 0 {
        let value = unsafe { rem.assume_init() };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&value as *const timespec).cast::<u8>(),
                size_of::<timespec>(),
            )
        };
        if let Err(e) = copy_out_raw(root, rmtp, bytes) {
            return e;
        }
    }
    ret
}

fn do_timer_create(root: usize, clk_id: c_int, evp: usize, timerid: usize) -> c_long {
    if timerid == 0 {
        return -(libc::EINVAL as c_long);
    }
    let mut ev_bytes = [0u8; 16];
    let ev_ptr = if evp == 0 {
        core::ptr::null()
    } else {
        if let Err(e) = copy_in_raw(root, evp, &mut ev_bytes) {
            return e;
        }
        ev_bytes.as_ptr().cast::<libc::sigevent>()
    };
    let mut id: libc::timer_t = 0;
    let ret = super::posix_timers::timer_create(clk_id as libc::clockid_t, ev_ptr, &mut id);
    if ret == 0 {
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&id as *const libc::timer_t).cast::<u8>(),
                size_of::<libc::timer_t>(),
            )
        };
        if let Err(e) = copy_out_raw(root, timerid, bytes) {
            return e;
        }
    }
    ret
}

fn do_timer_gettime(root: usize, timerid: c_int, value: usize) -> c_long {
    if value == 0 {
        return -(libc::EINVAL as c_long);
    }
    let mut out = core::mem::MaybeUninit::<libc::itimerspec>::zeroed();
    let ret = super::posix_timers::timer_gettime(timerid, out.as_mut_ptr());
    if ret == 0 {
        let out_val = unsafe { out.assume_init() };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&out_val as *const libc::itimerspec).cast::<u8>(),
                size_of::<libc::itimerspec>(),
            )
        };
        if let Err(e) = copy_out_raw(root, value, bytes) {
            return e;
        }
    }
    ret
}

fn do_timer_settime(
    root: usize,
    timerid: c_int,
    flags: c_int,
    value: usize,
    ovalue: usize,
) -> c_long {
    if value == 0 {
        return -(libc::EINVAL as c_long);
    }
    let mut inp = core::mem::MaybeUninit::<libc::itimerspec>::zeroed();
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(
            inp.as_mut_ptr().cast::<u8>(),
            size_of::<libc::itimerspec>(),
        )
    };
    if let Err(e) = copy_in_raw(root, value, bytes) {
        return e;
    }
    let mut old = core::mem::MaybeUninit::<libc::itimerspec>::zeroed();
    let old_ptr = if ovalue == 0 {
        core::ptr::null_mut()
    } else {
        old.as_mut_ptr()
    };
    let ret = super::posix_timers::timer_settime(timerid, flags, inp.as_ptr(), old_ptr);
    if ret == 0 && ovalue != 0 {
        let value = unsafe { old.assume_init() };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&value as *const libc::itimerspec).cast::<u8>(),
                size_of::<libc::itimerspec>(),
            )
        };
        if let Err(e) = copy_out_raw(root, ovalue, bytes) {
            return e;
        }
    }
    ret
}

fn do_sigaction(root: usize, signum: c_int, act: usize, oact: usize) -> c_long {
    if !(1..=63).contains(&signum) {
        return -(libc::EINVAL as c_long);
    }
    let mut act_buf = [0u64; 4];
    let act_ptr = if act == 0 {
        core::ptr::null()
    } else {
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(
                act_buf.as_mut_ptr().cast::<u8>(),
                size_of::<[u64; 4]>(),
            )
        };
        if let Err(e) = copy_in_raw(root, act, bytes) {
            return e;
        }
        act_buf.as_ptr()
    };
    let mut out_buf = [0u64; 4];
    let ret = super::posix_signals::signalaction_for(signum, act_ptr, out_buf.as_mut_ptr());
    if ret == 0 && oact != 0 {
        let bytes = unsafe {
            core::slice::from_raw_parts(out_buf.as_ptr().cast::<u8>(), size_of::<[u64; 4]>())
        };
        if let Err(e) = copy_out_raw(root, oact, bytes) {
            return e;
        }
    }
    ret as c_long
}

fn do_sigaltstack(root: usize, ss: usize, old_ss: usize) -> c_long {
    let mut inp = core::mem::MaybeUninit::<super::sigaltstack>::zeroed();
    let inp_ptr = if ss == 0 {
        core::ptr::null()
    } else {
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(
                inp.as_mut_ptr().cast::<u8>(),
                size_of::<super::sigaltstack>(),
            )
        };
        if let Err(e) = copy_in_raw(root, ss, bytes) {
            return e;
        }
        inp.as_ptr()
    };
    let mut old = core::mem::MaybeUninit::<super::sigaltstack>::zeroed();
    let old_ptr = if old_ss == 0 {
        core::ptr::null_mut()
    } else {
        old.as_mut_ptr()
    };
    let ret = super::posix_signals::sigaltstack(inp_ptr, old_ptr);
    if ret == 0 && old_ss != 0 {
        let bytes = unsafe {
            core::slice::from_raw_parts(old.as_ptr().cast::<u8>(), size_of::<super::sigaltstack>())
        };
        if let Err(e) = copy_out_raw(root, old_ss, bytes) {
            return e;
        }
    }
    ret as c_long
}

fn do_sigpending(root: usize, set: usize) -> c_long {
    if set == 0 {
        return -(libc::EINVAL as c_long);
    }
    let mut pending: u64 = 0;
    let ret = super::posix_signals::sigpending(&mut pending);
    if ret == 0
        && let Err(e) = copy_out_raw(root, set, &pending.to_ne_bytes())
    {
        return e;
    }
    ret as c_long
}

fn do_sigprocmask(root: usize, how: c_int, set: usize, oldset: usize) -> c_long {
    // `mask` must outlive the `set_ptr` branch: taking a pointer to a
    // block-local here is a dangling pointer, and the compiler is free to
    // reuse the slot for `old` before the call.
    let mut mask: u64 = 0;
    let set_ptr = if set == 0 {
        core::ptr::null()
    } else {
        let mut mask_bytes = mask.to_ne_bytes();
        if let Err(e) = copy_in_raw(root, set, &mut mask_bytes) {
            return e;
        }
        mask = u64::from_ne_bytes(mask_bytes);
        &mask as *const u64
    };
    let mut old: u64 = 0;
    let old_ptr = if oldset == 0 {
        core::ptr::null_mut()
    } else {
        &mut old as *mut u64
    };
    let ret = super::posix_signals::sigprocmask(how, set_ptr, old_ptr);
    if ret == 0
        && oldset != 0
        && let Err(e) = copy_out_raw(root, oldset, &old.to_ne_bytes())
    {
        return e;
    }
    ret as c_long
}

fn do_sigqueueinfo(root: usize, tid: c_int, sig: c_int, info: usize) -> c_long {
    let mut staged = core::mem::MaybeUninit::<super::siginfo_t>::zeroed();
    let info_ptr = if info == 0 {
        core::ptr::null()
    } else {
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(
                staged.as_mut_ptr().cast::<u8>(),
                size_of::<super::siginfo_t>(),
            )
        };
        if let Err(e) = copy_in_raw(root, info, bytes) {
            return e;
        }
        staged.as_ptr()
    };
    super::posix_signals::sigqueueinfo(tid, sig, info_ptr) as c_long
}

fn do_sigsuspend(root: usize, set: usize) -> c_long {
    if set == 0 {
        return -(libc::EINVAL as c_long);
    }
    let mut mask: u64 = 0;
    let mut mask_bytes = mask.to_ne_bytes();
    if let Err(e) = copy_in_raw(root, set, &mut mask_bytes) {
        return e;
    }
    mask = u64::from_ne_bytes(mask_bytes);
    super::posix_signals::sigsuspend(&mask as *const u64)
}

fn do_sigtimedwait(root: usize, set: usize, info: usize, timeout: usize) -> c_long {
    if set == 0 {
        return -(libc::EINVAL as c_long);
    }
    let mut mask: u64 = 0;
    let mut mask_bytes = mask.to_ne_bytes();
    if let Err(e) = copy_in_raw(root, set, &mut mask_bytes) {
        return e;
    }
    mask = u64::from_ne_bytes(mask_bytes);
    let mut ts = core::mem::MaybeUninit::<timespec>::zeroed();
    let ts_ptr = if timeout == 0 {
        core::ptr::null()
    } else {
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(ts.as_mut_ptr().cast::<u8>(), size_of::<timespec>())
        };
        if let Err(e) = copy_in_raw(root, timeout, bytes) {
            return e;
        }
        ts.as_ptr()
    };
    let mut siginfo = core::mem::MaybeUninit::<super::siginfo_t>::zeroed();
    let info_ptr = if info == 0 {
        core::ptr::null_mut()
    } else {
        siginfo.as_mut_ptr()
    };
    let ret = super::posix_signals::sigtimedwait(&mask as *const u64, info_ptr, ts_ptr);
    if ret > 0 && info != 0 {
        let bytes = unsafe {
            core::slice::from_raw_parts(
                siginfo.as_ptr().cast::<u8>(),
                size_of::<super::siginfo_t>(),
            )
        };
        if let Err(e) = copy_out_raw(root, info, bytes) {
            return e;
        }
    }
    ret
}
