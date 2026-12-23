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

//! Invaliding one hart's cached translations from another hart.
//!
//! `sfence.vma` invalidates on the hart that executes it and nowhere else, and
//! RISC-V gives no way to reach into another hart's TLB from software. A kernel
//! that changes a leaf another hart may be using has to interrupt that hart and
//! make *it* execute the instruction. Until this module existed, every
//! "publish the page-table write" in this kernel was a local `sfence.vma`, and
//! the comment on [`crate::arch::mmu::sync_kernel_mappings`] said so plainly:
//! the port simply assumed one hart.
//!
//! That assumption is wrong in one live case worth naming, because it is the
//! case that silently corrupts memory rather than crashing: `fork` demotes the
//! *parent's* writable leaves to copy-on-write, so that the parent's next store
//! takes a fault and copies. A parent thread running on another hart keeps its
//! writable translation, stores straight into the frame it now shares with the
//! child, and neither side ever learns. `mmap`/`munmap`/`mprotect` on a
//! multi-threaded process have the same shape.
//!
//! ## The protocol
//!
//! One global epoch, one per-hart record of the last epoch it has honoured:
//!
//! 1. the sender bumps [`EPOCH`], flushes its own TLB and records the new epoch
//!    for itself, then asserts `MSIP` on every other mapped hart;
//! 2. a receiving hart takes the software interrupt, clears it (the existing
//!    `MSI` arm) and returns to whatever it was doing;
//! 3. before it returns to U-mode, and on every trap in between, it compares
//!    [`EPOCH`] against its own record and flushes if it is behind.
//!
//! Step 3 is the part that makes this sound without waiting for
//! acknowledgements. The sender does not spin for replies, so a shootdown can
//! never deadlock against a hart that is holding the lock the sender wants. It
//! does not need to: this kernel runs in M-mode, which is never translated, so
//! no translation can be used by kernel code. The only place a stale entry can
//! do damage is user code, and every return to user code passes through
//! [`flush_if_stale`] first. A hart that is mid-syscall when the IPI lands
//! finishes the syscall, then flushes, then continues in user mode.
//!
//! The flush is a full one (`sfence.vma zero, zero`) and the epoch is global,
//! not per address space: any hart may be running any address space, and a
//! finer version would have to track which harts have which space active. That
//! bookkeeping is worth doing when shootdowns become frequent; at the rate the
//! kernel changes live leaves today — `fork`, `munmap`, `mprotect`, teardown —
//! one full flush per change is cheaper than the tracking would be.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::MAX_CORES;

/// The current invalidation epoch.
///
/// Starts at zero, and every hart starts having honoured zero, so boot costs
/// nothing: the comparison only fails once something has been invalidated.
static EPOCH: AtomicUsize = AtomicUsize::new(0);

/// The last epoch each hart has honoured, indexed by logical CPU.
static HONOURED: [AtomicUsize; MAX_CORES] = [const { AtomicUsize::new(0) }; MAX_CORES];

/// Whether the one-shot proof line has been printed.
static ANNOUNCED: AtomicBool = AtomicBool::new(false);

/// Whether a hart whose record is `honoured` still owes a flush for `epoch`.
///
/// Split out because it is the whole protocol, and because it is the only part
/// of this module that can be tested without a second hart.
#[inline]
const fn owes_flush(honoured: usize, epoch: usize) -> bool {
    honoured != epoch
}

/// Whether `me` should interrupt `cpu` to publish an invalidation.
#[inline]
const fn should_poke(me: usize, cpu: usize, cpu_is_mapped: bool) -> bool {
    cpu != me && cpu_is_mapped
}

/// Drop every cached translation on this hart.
#[inline]
fn flush_local() {
    // SAFETY: `sfence.vma` has no memory operand and no effect beyond this
    // hart's own translation caches.
    unsafe {
        core::arch::asm!("sfence.vma zero, zero", options(nostack));
    }
}

/// Invalidate every hart's cached translations, this one included.
pub(crate) fn shootdown() {
    let epoch = EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
    let me = super::current_cpu_id();
    // Local first: this hart is about to write page tables it may itself have
    // cached, and it must not take another fault on its own work.
    flush_local();
    if me < MAX_CORES {
        HONOURED[me].store(epoch, Ordering::Relaxed);
    }
    let mut poked = 0usize;
    for cpu in 0..super::cpu_count().min(MAX_CORES) {
        if !should_poke(me, cpu, super::hart_is_mapped(cpu)) {
            continue;
        }
        super::send_ipi(cpu);
        poked += 1;
    }
    if poked > 0 && !ANNOUNCED.swap(true, Ordering::Relaxed) {
        // One line, once, on the first shootdown that actually had someone to
        // tell. Boot invalidates kernel mappings before the secondary harts
        // are up, and that first call pokes nobody — announcing it would spend
        // the one line on a boot that has nothing to say. This is the only
        // evidence in a serial log that the path runs and reaches the harts it
        // thinks it does; after that the mechanism is silent.
        crate::kprintln!(
            "tlb: first shootdown of the boot poked {} other hart(s) on cpu {}",
            poked,
            me
        );
    }
}

/// Flush this hart if another hart has invalidated something since its last
/// trap.
///
/// Called from the trap return path, before the saved context is restored, so a
/// hart can never carry an entry the sender already retired back into U-mode.
/// The common case is two relaxed loads and a compare.
#[inline]
pub(crate) fn flush_if_stale() {
    let me = super::current_cpu_id();
    if me >= MAX_CORES {
        return;
    }
    let epoch = EPOCH.load(Ordering::Acquire);
    if !owes_flush(HONOURED[me].load(Ordering::Relaxed), epoch) {
        return;
    }
    flush_local();
    HONOURED[me].store(epoch, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's own harness, not the `std` one: a plain `#[test]` links
    // `std`'s test crate, whose panic handler collides with this crate's.
    use blueos_test_macro::test;

    #[test]
    fn a_hart_that_has_honoured_the_epoch_owes_nothing() {
        assert!(!owes_flush(7, 7));
        assert!(owes_flush(7, 8));
        // A record that is somehow ahead of the epoch must not spin flushing
        // forever: it is unequal, so it flushes once and stores the epoch it
        // saw, which brings the two back together.
        assert!(owes_flush(9, 8));
    }

    #[test]
    fn a_shootdown_pokes_every_other_mapped_hart_and_never_itself() {
        // Hart 1 is the caller, hart 2 has never run bootstrap, harts 0 and 3
        // are running: the two running harts get an IPI, the caller does not,
        // and the unmapped slot is skipped rather than poked into a CLINT
        // register that no hart owns.
        let me = 1;
        let mapped = [true, true, false, true];
        let hit: [bool; 4] = core::array::from_fn(|cpu| should_poke(me, cpu, mapped[cpu]));
        assert_eq!(hit, [true, false, false, true]);
    }
}
