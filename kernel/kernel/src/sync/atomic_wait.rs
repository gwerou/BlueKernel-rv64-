// Copyright (c) 2025 vivo Mobile Communication Co., Ltd.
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

extern crate alloc;
use crate::{
    arch, debug,
    error::{code, Error},
    scheduler,
    scheduler::{wait_queue, InsertMode, WaitEntry, WaitQueue},
    static_arc, support,
    sync::SpinLock,
    thread,
    thread::{Thread, ThreadNode},
    time::Tick,
    trace,
    types::{
        impl_simple_intrusive_adapter, Arc, ArcList, ArcListIterator, AtomicIlistHead as ListHead,
        StaticListOwner, UniqueListHead,
    },
    with_iou,
};
use core::{
    ops::DerefMut,
    sync::atomic::{AtomicUsize, Ordering},
};

impl_simple_intrusive_adapter!(Sync, AtomicWaitEntry, sync_node);

type Head = ListHead<AtomicWaitEntry, Sync>;
// An AtomicWaitEntry might be accessed by multiple threads, so we use Arc here.
type EntryNode = Arc<AtomicWaitEntry>;
type EntryListHead = UniqueListHead<AtomicWaitEntry, Sync, SyncEntry>;

#[derive(Default, Debug)]
pub struct SyncEntry;

impl const StaticListOwner<AtomicWaitEntry, Sync> for SyncEntry {
    fn get() -> &'static Arc<SpinLock<Head>> {
        &SYNC_ENTRIES
    }
}

#[derive(Debug)]
pub struct AtomicWaitEntry {
    sync_node: EntryListHead,
    addr: usize,
    pending: SpinLock<WaitQueue>,
}

impl AtomicWaitEntry {
    pub fn init(&self) -> bool {
        return self.pending.irqsave_lock().init();
    }

    pub fn addr(&self) -> usize {
        self.addr
    }

    pub fn new(addr: usize) -> Self {
        Self {
            sync_node: EntryListHead::new(),
            addr,
            pending: SpinLock::new(WaitQueue::new()),
        }
    }
}

static_arc! {
    SYNC_ENTRIES(SpinLock<Head>, SpinLock::new(Head::new())),
}

/// The queue key for a word that lives in a user address space.
///
/// Two processes can map unrelated words at the same virtual address, and a
/// wake in one must not reach the other: folding the address-space root into
/// the key keeps them apart, and the same word in the same process always
/// produces the same key.
///
/// Lives here rather than in the `futex(2)` handler because the thread
/// retirement path wakes the same queue for a `CLONE_CHILD_CLEARTID` word: one
/// derivation, so a joiner cannot end up queued on a key the clearer never
/// computes.
pub(crate) fn user_word_key(root: usize, addr: usize) -> usize {
    root.rotate_left(17) ^ addr
}

/// Zero a user word and wake everyone waiting on it.
///
/// This is the death notification `pthread_join` blocks on: the thread
/// group's last act is to clear the word `set_tid_address(2)` or
/// `clone(CLONE_CHILD_CLEARTID)` named, and a waiter's `FUTEX_WAIT` on the old
/// value returns because of the wake below, not because of a timeout.
///
/// Best effort by design: a word that has already gone away (the address space
/// is torn down under the dying thread) leaves nothing to notify, and a failure
/// to notify must not stop the thread from dying.
///
/// Only the target with a user address space has such a word; elsewhere the
/// caller has nothing to register in the first place.
#[cfg(all(paging, target_arch = "riscv64"))]
pub fn clear_word_and_wake(root: usize, addr: usize) {
    if addr & (core::mem::size_of::<u32>() - 1) != 0 {
        return;
    }
    if crate::mm::user_access::copy_to_user(root, addr, &0u32.to_ne_bytes()).is_err() {
        return;
    }
    // The count is `usize::MAX`: every waiter on this word is joining the same
    // thread, so there is no reason to wake fewer than all of them. A failure
    // is not acted on — the thread is dying either way, and the joiner's own
    // timeout is what has to cover a queue that has already gone.
    let _woken = atomic_wake_at(user_word_key(root, addr), usize::MAX);
}

/// Wait on the word at `addr` unless it no longer holds `val`.
///
/// The word itself is read through `current`, not through a reference: a
/// caller can name a word the kernel cannot dereference directly, such as a
/// thread's `futex(2)` word inside a user address space. `current` must return
/// the word's value as of the moment it is called, and it is called twice —
/// once to answer the fast path, once with [`SYNC_ENTRIES`] held, which is what
/// closes the race between "the value is still `val`" and "this thread is
/// queued": a waker takes the same lock, so it either sees this thread or this
/// thread sees the new value.
///
/// `current` runs with IRQs disabled on the second call, so it must not sleep
/// or block; a page-table walk and a load is what it is meant to be.
///
/// # Errors
/// - [`code::EAGAIN`] — the word is not `val` any more (or never was).
/// - [`code::ETIMEDOUT`] — `timeout` ticks elapsed without a wake.
pub fn atomic_wait_at(
    addr: usize,
    current: impl FnMut() -> usize,
    val: usize,
    timeout: Tick,
) -> Result<(), Error> {
    atomic_wait_inner(addr, current, val, timeout)
}

pub fn atomic_wait(atom: &AtomicUsize, val: usize, timeout: Tick) -> Result<(), Error> {
    let addr = atom as *const _ as usize;
    atomic_wait_inner(addr, || atom.load(Ordering::Acquire), val, timeout)
}

fn atomic_wait_inner(
    addr: usize,
    mut current: impl FnMut() -> usize,
    val: usize,
    timeout: Tick,
) -> Result<(), Error> {
    if current() != val {
        return Err(code::EAGAIN);
    }
    // We should not wait in IRQ.
    let mut w = EntryListHead::lock();
    // Make the second check.
    if current() != val {
        return Err(code::EAGAIN);
    }
    let mut entry = None;
    for e in ArcListIterator::new(w.get_list_mut(), None) {
        if e.addr() == addr {
            entry = Some(e);
            break;
        }
    }
    let entry = entry.map_or_else(
        || {
            let entry = Arc::new(AtomicWaitEntry::new(addr));
            entry.init();
            w.insert(entry.clone());
            entry
        },
        |e| unsafe { Arc::clone_from(e) },
    );
    let t = scheduler::current_thread();
    let mut we = entry.pending.lock();
    we.take_irq_guard(w.get_guard_mut());
    drop(w);
    #[cfg(debugging_scheduler)]
    crate::trace!(
        "[TH:0x{:x}] will be waiting @ 0x{:x}",
        scheduler::current_thread_id(),
        addr
    );
    let reached_deadline;
    with_iou!(|borrowed_wait_entry| {
        let mut wait_entry = WaitEntry::new(t);
        borrowed_wait_entry =
            wait_queue::insert(we.deref_mut(), &mut wait_entry, InsertMode::InsertToEnd).unwrap();
        reached_deadline = scheduler::suspend_me_for(timeout, Some(we));
        w = EntryListHead::lock();
        we = entry.pending.lock();
        borrowed_wait_entry = we.pop(borrowed_wait_entry).unwrap();
    });
    if we.is_empty() {
        w.detach(&mut entry.clone());
    }
    if reached_deadline {
        return Err(code::ETIMEDOUT);
    }
    Ok(())
}

pub fn atomic_wake(atom: &AtomicUsize, how_many: usize) -> Result<usize, Error> {
    atomic_wake_at(atom as *const _ as usize, how_many)
}

/// Wake up to `how_many` threads waiting on the word at `addr`.
///
/// The counterpart of [`atomic_wait_at`]: it takes the address instead of a
/// reference, so a caller whose word lives in user memory can wake the threads
/// that queued on it. Returns how many were woken, which is what `futex(2)`
/// reports.
pub fn atomic_wake_at(addr: usize, how_many: usize) -> Result<usize, Error> {
    if how_many == 0 {
        return Ok(0);
    }
    #[cfg(debugging_scheduler)]
    crate::trace!(
        "[TH:0x{:x}] Waking up @ 0x{:x}",
        scheduler::current_thread_id(),
        addr
    );
    let mut woken = 0;
    let mut w = EntryListHead::lock();
    let mut entry = None;
    for e in ArcListIterator::new(w.get_list_mut(), None) {
        if e.addr() == addr {
            entry = Some(unsafe { Arc::clone_from(e) });
            break;
        }
    }
    let Some(entry) = entry else {
        return Ok(woken);
    };
    let mut we = entry.pending.lock();
    we.take_irq_guard(w.get_guard_mut());
    drop(w);
    for next in we.iter() {
        if scheduler::queue_ready_thread(thread::SUSPENDED, next.thread.clone()).is_err() {
            continue;
        }
        #[cfg(debugging_scheduler)]
        crate::trace!(
            "[TH:0x{:x}] Woken up 0x{:x}",
            scheduler::current_thread_id(),
            Thread::id(&next.thread)
        );
        woken += 1;
        if woken == how_many {
            break;
        }
    }
    drop(we);
    #[cfg(debugging_scheduler)]
    crate::trace!(
        "[TH:0x{:x}] woken up {} threads",
        scheduler::current_thread_id(),
        woken
    );
    if woken > 0 {
        scheduler::yield_me_now_or_later();
    }
    Ok(woken)
}

#[cfg(cortex_m)]
#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;
    use core::sync::atomic::{AtomicUsize, Ordering};

    static ATOM: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn test_atomic_wait_timeout() {
        let result = atomic_wait(&ATOM, 0, Tick(10));
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), code::ETIMEDOUT);
        atomic_wake(&ATOM, 1);
    }
}
