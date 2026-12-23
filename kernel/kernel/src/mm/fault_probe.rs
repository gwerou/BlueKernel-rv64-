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

//! Where a demand fault spends its time.
//!
//! The boot benchmark prices a fault (`fault` on the `perf ok` line) against a
//! store to a page that is already present (`touch`), and the ratio is two
//! orders of magnitude: a fault is not a slow store, it is a different kind of
//! event. What the ratio does not say is which part of the path is the
//! expensive one — allocating, zeroing, registering with the COW table,
//! installing the leaf, or the trap machinery that wraps them.
//!
//! This probe answers that for [`SAMPLES`] demand faults taken from the middle of
//! a burst, after [`WARMUP`] have gone by, and then switches itself off. A boot only has to be measured once; after the
//! count is reached each stage costs one relaxed load and a predictable branch,
//! and nothing is printed.
//!
//! The numbers are wall-clock times from `rdtime` (QEMU `virt`'s 10 MHz
//! timebase, so one tick is 100 ns), and one sample is one fault on one hart at
//! a time — see [`OWNER`]. They are compared against the payload's own `fault`
//! figure, which brackets the same work plus trap entry and exit, the
//! copy-on-write probe that runs first and declines, and the arm's own
//! bookkeeping — so whatever is left over is those, not a hole in the
//! accounting.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// How many demand faults are broken down before the probe goes quiet.
const SAMPLES: usize = 8;

/// How many faults are passed over before the window opens.
///
/// The first faults of a boot are not a fault: they allocate the intermediate
/// page table levels, grow the allocator's free lists and touch cold memory for
/// the first time, and their sum comes to four times what the payload measures
/// over a warm range of pages. Opening the window in the middle of a burst is
/// what makes these numbers comparable with the payload's `fault` figure.
const WARMUP: usize = 100;

/// QEMU `virt`'s `timebase-frequency`. Only used to turn ticks into ns.
const NS_PER_TICK: u64 = 100;

/// The stages of one demand fault, in the order they run.
///
/// Every one is measured separately because they have different owners: the
/// lookup belongs to the trap handler's decision to repair, the rest to
/// [`crate::mm::address_space::AddressSpace::demand_zero_page`].
#[derive(Clone, Copy)]
pub(crate) enum Stage {
    /// Finding the VMA that covers the faulting address.
    FindVma = 0,
    /// Taking a frame from the buddy allocator.
    Alloc = 1,
    /// Zeroing the frame through the direct map.
    Zero = 2,
    /// The same clear, run again immediately on the same frame.
    ///
    /// Never part of a fault: it exists to say whether [`Stage::Zero`] is bound
    /// by the stores or by the memory behind them. A frame from the buddy
    /// allocator is cold — nothing has read or written it recently — while the
    /// second clear runs over lines this hart has just written. If the second
    /// one is much cheaper, the cost is the cold memory and no store loop can
    /// fix it; if the two are close, it is the instructions and a wider store
    /// will.
    ZeroAgain = 3,
    /// Registering the frame with the COW refcount table.
    Cow = 4,
    /// Building the leaf and walking the page table to it.
    Map = 5,
    /// `sfence.vma` for the one page.
    Flush = 6,
    /// Waiting for the address space's lock to look the VMA up.
    ///
    /// Inside [`Stage::FindVma`], not beside it: the lookup stage prices the
    /// lock and the search together, and this half says how much of it was
    /// queueing behind other harts. Four harts fault through the same lock
    /// during boot, and a stage that is mostly waiting is not a slow search.
    VmaWait = 7,
    /// Waiting for the same lock to install the leaf.
    ///
    /// Inside [`Stage::Map`], on the same terms.
    MapWait = 8,
    /// Nothing: two reads of the counter with no work between them.
    ///
    /// Every other stage is the difference of two `rdtime`s, so every other
    /// stage includes whatever those two reads cost. That cost is not free and
    /// its size is not obvious — in QEMU `rdtime` is a translated helper call,
    /// on a plain core it is one CSR read — and every number in this file is
    /// larger than the truth by it. Measured once per fault, on an empty
    /// interval, it is also the smallest interval this probe can resolve.
    Overhead = 9,
    /// The same empty interval, taken at the end of the fault instead of the
    /// start.
    ///
    /// The first two runs disagreed by 45% between guests of the same run, which
    /// is not something an empty interval can do if the counter costs what the
    /// counter costs, and the two differ only in where they run: the first one
    /// follows the `compare_exchange` that claims the sample and lands in a
    /// translation block that has just been left, while the second runs in a
    /// warm one. If that is the whole story, the cold figure is an artefact of
    /// the probe's own bookkeeping and the warm one is the cost every stage
    /// actually pays.
    OverheadLast = 10,
}

impl Stage {
    /// Number of stages, for the accumulator array.
    const ALL: usize = 11;
}

/// Demand faults seen so far, including the ones passed over. The window is
/// `WARMUP .. WARMUP + SAMPLES`.
static ATTEMPT: AtomicUsize = AtomicUsize::new(0);

/// Demand faults recorded so far; the probe prints when this reaches
/// [`SAMPLES`].
static SAMPLED: AtomicUsize = AtomicUsize::new(0);

/// The hart allowed to record right now: `0` when nobody is, otherwise the
/// hart id plus one.
///
/// Four harts fault concurrently during boot. Without this, two faults in
/// flight at the same time both add their elapsed ticks to the same
/// accumulators, and the "mean over eight faults" silently becomes a mean over
/// however much wall time four overlapping faults took — the first attempt at
/// this probe reported a sum four times the payload's own per-fault cost.
/// Claiming the whole fault makes each sample one fault on one hart.
static OWNER: AtomicUsize = AtomicUsize::new(0);

/// This hart's value in [`OWNER`]. Hart ids are small; `+ 1` keeps `0` for
/// "nobody".
#[inline]
fn me() -> usize {
    crate::arch::current_cpu_id() + 1
}

/// Accumulated ticks per stage, indexed by [`Stage`].
static TICKS: [AtomicU64; Stage::ALL] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// The counter, read directly.
///
/// `rdtime` is Zicntr and readable from M-mode on every hart this kernel runs
/// on; `mcounteren` only gates the lower privilege levels, so this is a CSR
/// read and not a trap.
#[inline]
fn ticks() -> u64 {
    let now: u64;
    // SAFETY: the time CSR is a read-only counter with no effect on memory or
    // on the surrounding code's state.
    unsafe { core::arch::asm!("rdtime {now}", now = out(reg) now, options(nomem, nostack)) };
    now
}

/// Whether this fault's stages should be timed, and if so, take the sample.
///
/// Returns `false` when the budget is spent or another hart is already timing a
/// fault. Every fault that returns `true` must call [`end_fault`], including on
/// the paths that fail to repair.
#[inline]
pub(crate) fn begin_fault() -> bool {
    let seen = ATTEMPT.fetch_add(1, Ordering::Relaxed);
    if !(WARMUP..WARMUP + SAMPLES).contains(&seen) {
        return false;
    }
    OWNER
        .compare_exchange(0, me(), Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
}

/// Whether this hart holds the sample right now.
///
/// For work that is only worth doing because it is being measured — the second
/// clear of a frame, which exists to separate two costs — the caller asks first
/// rather than relying on a [`Probe`] that may not be taken.
#[inline]
pub(crate) fn sampling_here() -> bool {
    OWNER.load(Ordering::Relaxed) == me()
}

/// Prices the counter itself for this fault.
///
/// Called once per sample, right after the sample is claimed, so that every
/// stage on the line can be read net of it. Does nothing when this fault is not
/// the sampled one — [`Probe::begin`] is the gate.
#[inline]
pub(crate) fn sample_overhead() {
    let _empty = Probe::begin(Stage::Overhead);
}

/// Prices the counter again at the end of the fault, in a warm block.
#[inline]
pub(crate) fn sample_overhead_last() {
    let _empty = Probe::begin(Stage::OverheadLast);
}

/// Ends a sample that repaired its page: counts it, and prints the breakdown on
/// the last one.
pub(crate) fn end_fault() {
    // The empty interval again, at the other end of the fault: see
    // [`Stage::OverheadLast`].
    sample_overhead_last();
    OWNER.store(0, Ordering::Release);
    if SAMPLED.fetch_add(1, Ordering::Relaxed) + 1 != SAMPLES {
        return;
    }
    let mean =
        |stage: Stage| TICKS[stage as usize].load(Ordering::Relaxed) * NS_PER_TICK / SAMPLES as u64;
    crate::kprintln!(
        "fault-probe: {} demand faults after {}, ns each: find-vma {} alloc {} zero {} zero-again {} cow {} map {} flush {}; of that, waiting on the lock: vma {} map {}; the counter itself: {} cold {} warm",
        SAMPLES,
        WARMUP,
        mean(Stage::FindVma),
        mean(Stage::Alloc),
        mean(Stage::Zero),
        mean(Stage::ZeroAgain),
        mean(Stage::Cow),
        mean(Stage::Map),
        mean(Stage::Flush),
        mean(Stage::VmaWait),
        mean(Stage::MapWait),
        mean(Stage::Overhead),
        mean(Stage::OverheadLast),
    );
}

/// Ends a sample that did not repair its page: hands the sample back without
/// counting it.
///
/// A fault that falls through to the fatal arm has timed a prefix of the work
/// and would drag the means down, so it is returned rather than recorded.
pub(crate) fn abandon_fault() {
    OWNER.store(0, Ordering::Release);
}

/// Times one stage of a fault for as long as it is alive.
///
/// Recording happens on drop, so a stage that returns early — which the
/// allocator and the mapper both do — is still measured, and the call site does
/// not have to name an end point.
pub(crate) struct Probe {
    start: u64,
    stage: Stage,
}

impl Probe {
    /// Starts timing `stage`, or returns `None` when this fault is not the one
    /// being sampled.
    #[inline]
    pub(crate) fn begin(stage: Stage) -> Option<Probe> {
        if OWNER.load(Ordering::Relaxed) != me() {
            return None;
        }
        Some(Probe {
            start: ticks(),
            stage,
        })
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let elapsed = ticks().saturating_sub(self.start);
        TICKS[self.stage as usize].fetch_add(elapsed, Ordering::Relaxed);
    }
}
