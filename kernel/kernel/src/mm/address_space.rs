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

extern crate alloc;

#[cfg(all(paging, target_arch = "riscv64"))]
mod brk;
#[cfg(all(paging, target_arch = "riscv64"))]
use brk::Brk;
#[cfg(paging)]
mod user_stack;
#[cfg(paging)]
pub use user_stack::UserStackLayout;
#[cfg(paging)]
mod stack_startup;
#[cfg(paging)]
pub use crate::loader::startup::stack::StackStart as UserStackStart;

#[cfg(all(paging, target_arch = "riscv64"))]
use crate::allocator::frame::BuddyPagingAlloc;
#[cfg(all(paging, target_arch = "riscv64"))]
use crate::allocator::BUDDY_ALLOC;
#[cfg(all(paging, target_arch = "riscv64"))]
use crate::mm::{
    cow,
    paging::mapper::{protect_leaf_root, rewrite_leaf_root, translate_root},
};
#[cfg(paging)]
use crate::mm::{CachePolicy, MemType};
#[cfg(paging)]
use crate::{
    arch::page::PageEntry,
    mm::{
        paging::{
            first_fit::FirstFitFrameAllocator, mapper::PageMapper, FrameAllocator, PageFormat,
        },
        MemAttribute, PhysicalAddress, VirtualAddress,
    },
};
use crate::{error, mm::MemFlags, sync::SpinLock};
use alloc::collections::BTreeMap;
#[cfg(paging)]
use alloc::vec::Vec;
#[cfg(paging)]
use blueos_header::startup::StartupArguments;

#[cfg(paging)]
pub const MMAP_MIN_DEFAULT: usize = PageEntry::PAGE_SIZE;
// Automatic-placement preference; explicit reservations may use lower addresses.
#[cfg(not(paging))]
pub const MMAP_MIN_DEFAULT: usize = 4096;

/// What backs a VMA's pages.
///
/// The distinction only shows up on the fault path and on teardown: anonymous
/// pages are allocated per fault and owned by the address space, while device
/// pages already exist somewhere in physical memory and must never be freed
/// here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backing {
    /// Frames are allocated and zeroed on first touch, then owned by this
    /// address space.
    Anonymous,
    /// Frames belong to a device. `phys` is the physical address of the VMA's
    /// first byte; a fault maps the page that covers the faulting VA. The
    /// address space only ever removes the mapping, never the frames.
    Device { phys: usize },
}

impl Backing {
    /// The backing of a sub-range that begins `delta` bytes after this one.
    fn shifted(self, delta: usize) -> Self {
        match self {
            Self::Anonymous => Self::Anonymous,
            Self::Device { phys } => Self::Device {
                phys: phys.saturating_add(delta),
            },
        }
    }

    /// `true` when the pages belong to a device rather than to this space.
    pub fn is_device(self) -> bool {
        matches!(self, Self::Device { .. })
    }
}

/// A contiguous virtual-address range `[start, end)`
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Vma {
    start: usize,
    end: usize,
    flags: MemFlags,
    backing: Backing,
}

impl Vma {
    /// Returns [`error::code::EINVAL`] if the range is empty or inverted
    /// (`start >= end`).
    pub const fn new(start: usize, end: usize, flags: MemFlags) -> Result<Self, error::Error> {
        if start >= end {
            return Err(error::code::EINVAL);
        }
        Ok(Self {
            start,
            end,
            flags,
            backing: Backing::Anonymous,
        })
    }

    /// A range whose pages are the device memory at `phys`.
    ///
    /// Both ends and `phys` must be page aligned: a device page is mapped whole,
    /// so a byte-granular range could never be faulted in correctly.
    ///
    /// # Errors
    /// - [`error::code::EINVAL`] — empty or inverted range, or any of `start`,
    ///   `end`, `phys` not a page multiple.
    pub fn new_device(
        start: usize,
        end: usize,
        flags: MemFlags,
        phys: usize,
    ) -> Result<Self, error::Error> {
        const PAGE: usize = 4096;
        if start >= end
            || !start.is_multiple_of(PAGE)
            || !end.is_multiple_of(PAGE)
            || !phys.is_multiple_of(PAGE)
        {
            return Err(error::code::EINVAL);
        }
        Ok(Self {
            start,
            end,
            flags,
            backing: Backing::Device { phys },
        })
    }

    /// What backs these pages.
    pub fn backing(&self) -> Backing {
        self.backing
    }

    pub fn start(&self) -> usize {
        self.start
    }

    pub fn end(&self) -> usize {
        self.end
    }

    pub fn flags(&self) -> MemFlags {
        self.flags
    }

    pub fn len(&self) -> usize {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.end == self.start
    }

    /// `true` when `addr` lies in `[start, end)`.
    pub fn contains(&self, addr: usize) -> bool {
        self.start <= addr && addr < self.end
    }

    pub(crate) fn set_end(&mut self, new_end: usize) -> Result<(), error::Error> {
        if new_end <= self.start {
            return Err(error::code::EINVAL);
        }
        self.end = new_end;
        Ok(())
    }

    /// Change `start`. Because `start` is the BTreeMap key, the caller **must**
    /// remove the node from the tree and re-insert it under the new key after
    /// this call (see the [`AddressSpace`] invariant). Re-validates
    /// `start < end`.
    pub(crate) fn set_start(&mut self, new_start: usize) -> Result<(), error::Error> {
        if new_start >= self.end {
            return Err(error::code::EINVAL);
        }
        self.start = new_start;
        Ok(())
    }

    pub(crate) fn set_flags(&mut self, flags: MemFlags) {
        self.flags = flags;
    }
}

#[cfg(paging)]
#[must_use = "dropping the state releases its inactive mappings and tables"]
struct AddressSpaceState<F: FrameAllocator> {
    vmas: BTreeMap<usize, Vma>,
    mapper: PageMapper<F>,
    user_stack: Option<UserStackLayout>,
}

#[cfg(not(paging))]
struct AddressSpaceState {
    vmas: BTreeMap<usize, Vma>,
}

#[cfg(not(paging))]
impl AddressSpaceState {
    fn manages_vma(&self, _start: usize) -> bool {
        false
    }
}

#[cfg(all(paging, not(target_arch = "riscv64")))]
type State = AddressSpaceState<&'static FirstFitFrameAllocator>;
#[cfg(all(paging, target_arch = "riscv64"))]
type State = AddressSpaceState<&'static BuddyPagingAlloc>;
#[cfg(not(paging))]
type State = AddressSpaceState;

/// Frame source for paging-supported address spaces.
///
/// RV64 keeps its frames in the buddy heap (the only heap there), while the
/// other paging boards use the boot first-fit allocator.
#[cfg(all(paging, not(target_arch = "riscv64")))]
type ActiveFrameAllocator = FirstFitFrameAllocator;
#[cfg(all(paging, target_arch = "riscv64"))]
type ActiveFrameAllocator = BuddyPagingAlloc;

/// A process's independent virtual address space.
///
/// Paging spaces own inactive page tables and any initialized user-stack backing.
/// Destruction releases backing before the tables. Hardware activation and TLB
/// lifetime management must be integrated before installing the root on a CPU.
#[must_use = "dropping an address space releases its inactive mappings and tables"]
pub struct AddressSpace {
    state: SpinLock<State>,
    mmap_min: usize,
    /// Where this space's `brk` heap starts and how far it currently reaches.
    /// Kept beside the tree it describes so `fork` copies it with the mappings;
    /// see the `brk` submodule for why it is sticky.
    #[cfg(all(paging, target_arch = "riscv64"))]
    brk: SpinLock<Brk>,
}

impl AddressSpace {
    /// Create an empty address space without changing the active CPU mappings.
    ///
    /// Paging systems require the boot frame allocator and kernel direct map
    /// to be initialized. Returns [`error::code::ENOMEM`] if no root-table frame
    /// can be allocated.
    pub fn new() -> Result<Self, error::Error> {
        #[cfg(paging)]
        {
            Self::new_with_allocator(ActiveFrameAllocator::instance())
        }
        #[cfg(not(paging))]
        {
            Ok(Self {
                state: SpinLock::new(AddressSpaceState {
                    vmas: BTreeMap::new(),
                }),
                mmap_min: MMAP_MIN_DEFAULT,
            })
        }
    }

    #[cfg(paging)]
    fn new_with_allocator(allocator: &'static ActiveFrameAllocator) -> Result<Self, error::Error> {
        Ok(Self {
            state: SpinLock::new(AddressSpaceState::new(allocator)?),
            mmap_min: MMAP_MIN_DEFAULT,
            #[cfg(all(paging, target_arch = "riscv64"))]
            brk: SpinLock::new(Brk::UNSET),
        })
    }

    /// Physical root of this space's inactive user page table.
    #[cfg(paging)]
    pub fn root_address(&self) -> PhysicalAddress {
        self.state.irqsave_lock().mapper.root_address()
    }

    /// Allocate a fixed-size initial user stack at the user address limit.
    ///
    /// The usable size must be a nonzero page multiple. One additional lower
    /// guard page is reserved but remains unmapped. Stack pages are zeroed,
    /// user-readable/writable and non-executable. The table must remain inactive;
    /// this does not set a CPU stack pointer or write a process startup frame.
    ///
    /// # Errors
    /// - [`error::code::EINVAL`] — invalid size or insufficient address range.
    /// - [`error::code::EEXIST`] — a stack exists or either reservation overlaps.
    /// - [`error::code::ENOMEM`] — backing or page-table frame allocation failed.
    #[cfg(paging)]
    pub fn init_user_stack(&self, size: usize) -> Result<UserStackLayout, error::Error> {
        let top = self.user_end();
        self.state.irqsave_lock().init_user_stack(top, size)
    }

    /// Snapshot of the initial user stack; the address space retains ownership.
    #[cfg(paging)]
    pub fn user_stack(&self) -> Option<UserStackLayout> {
        self.state.irqsave_lock().user_stack
    }

    /// Copy kernel bytes into this space's initial user stack, without activating it.
    ///
    /// The entire destination is checked before copying. Empty writes may use
    /// the exclusive stack top. All mappings must still be inactive; callers
    /// must finish initialization before publishing the stack to a user thread.
    /// This is a preparation interface, not runtime `copy_to_user`.
    ///
    /// Returns `ENOENT` without a stack, `EINVAL` for an out-of-stack or
    /// overflowing range, and `EIO` for inconsistent stack metadata/backing.
    #[cfg(paging)]
    pub fn write_user_stack(&self, destination: usize, bytes: &[u8]) -> Result<(), error::Error> {
        self.state
            .irqsave_lock()
            .write_user_stack(destination, bytes)
    }

    /// Find the lowest `align`-aligned, `len`-sized free hole in
    /// `[mmap_min, user_end)`. Returns the hole start, or `None` if none fits.
    /// The range is not reserved by this call; the caller must reserve it.
    #[cfg(paging)]
    pub fn find_free_range(&self, len: usize, align: usize) -> Option<usize> {
        self.state
            .irqsave_lock()
            .find_free_range(self.mmap_min, self.user_end(), len, align)
    }

    /// Back an exclusively reserved `[start, start+len)` image range with
    /// zeroed, user read/write frames and register its VMA. The table stays
    /// inactive. On failure no VMA or mapping is left behind.
    ///
    /// `flags` must include READ and WRITE; the loader grants those for the
    /// initial copy/BSS phase and narrows them later via [`Self::protect_image`].
    #[cfg(paging)]
    pub fn load_image_range(
        &self,
        start: usize,
        len: usize,
        flags: MemFlags,
    ) -> Result<(), error::Error> {
        self.validate_range(start, start.checked_add(len).ok_or(error::code::EINVAL)?)?;
        self.state
            .irqsave_lock()
            .load_image_range(start, len, flags)
    }

    /// Release a loaded image range: retire its mappings and drop all of its
    /// VMA fragments.
    #[cfg(paging)]
    pub fn release_image(&self, start: usize, len: usize) {
        self.state.irqsave_lock().release_image(start, len)
    }

    /// Rewrite the access attributes of a loaded image range in place, in
    /// both the page table and the VMA tree (the covering VMA is split at the
    /// range boundaries). `flags` with no READ/WRITE/EXECUTE revokes access
    /// (NONE) while retaining backing; otherwise the range becomes accessible
    /// with `flags`.
    #[cfg(paging)]
    pub fn protect_image(
        &self,
        start: usize,
        len: usize,
        flags: MemFlags,
    ) -> Result<(), error::Error> {
        self.state.irqsave_lock().protect_image(start, len, flags)
    }

    /// Copy kernel bytes into a loaded image range. The destination must lie
    /// inside a VMA mapped with READ|WRITE|USER. The table stays inactive; this
    /// is a preparation interface, not runtime `copy_to_user`.
    #[cfg(paging)]
    pub fn write_image(&self, destination: usize, bytes: &[u8]) -> Result<(), error::Error> {
        self.state.irqsave_lock().write_image(destination, bytes)
    }

    /// Read bytes from a loaded image range into a kernel buffer. The source
    /// must lie inside a VMA mapped with READ|USER and have a valid leaf on
    /// every page (the live permission gate). The table stays inactive.
    #[cfg(paging)]
    pub fn read_image(&self, source: usize, bytes: &mut [u8]) -> Result<(), error::Error> {
        self.state.irqsave_lock().read_image(source, bytes)
    }

    /// Zero `len` bytes of a loaded image range starting at `destination`.
    #[cfg(paging)]
    pub fn zero_image(&self, destination: usize, len: usize) -> Result<(), error::Error> {
        self.state.irqsave_lock().zero_image(destination, len)
    }

    /// Build a native-word ELF-style startup stack in the inactive address space.
    ///
    /// Writes `argc`, null-terminated `argv`/`envp` pointer arrays, and `auxv`
    /// pairs followed by `(AT_NULL, 0)`. Input strings exclude their terminating
    /// NUL and may contain arbitrary non-NUL bytes. Auxiliary keys must be
    /// nonzero; values and ABI-specific entries are supplied by the caller.
    /// Optional `execfn` and `random` payloads are copied onto the stack.
    /// The returned SP is 16-byte aligned. No CPU registers are changed.
    ///
    /// Validation and backing checks precede all writes, under the state lock.
    /// A successful rebuild replaces the prior startup image; callers must not
    /// publish its addresses until preparation is complete.
    ///
    /// Returns `ENOENT` without a stack, `EINVAL` for embedded NUL/AT_NULL,
    /// `ENOSPC` if the image does not fit, or `EIO` for inconsistent backing.
    #[cfg(paging)]
    pub fn build_user_stack(
        &self,
        args: &StartupArguments<'_, [u8]>,
    ) -> Result<UserStackStart, error::Error> {
        self.state.irqsave_lock().build_startup_stack(args)
    }

    /// Default lower bound for future mmap address selection.
    pub fn mmap_min(&self) -> usize {
        self.mmap_min
    }

    /// Exclusive upper bound for this space's virtual-address intervals.
    pub fn user_end(&self) -> usize {
        #[cfg(paging)]
        {
            // The window the format can actually map, not the width of the
            // encoded address: on Sv39 those differ by one bit, and a bound one
            // bit too high hands out VAs the hardware never resolves.
            1usize << <PageEntry as PageFormat>::VA_WINDOW_BITS
        }
        #[cfg(not(paging))]
        {
            usize::MAX
        }
    }

    fn validate_range(&self, start: usize, end: usize) -> Result<(), error::Error> {
        if start >= end || end > self.user_end() {
            return Err(error::code::EINVAL);
        }
        Ok(())
    }

    /// Insert `vma` into this address space.
    ///
    /// Returns [`error::code::EINVAL`] if the range is outside the user address
    /// space, or [`error::code::EEXIST`] if it overlaps an existing VMA. On
    /// failure the space is left unchanged. Byte-granular explicit reservations
    /// may start below [`Self::mmap_min`]; this only registers metadata.
    pub fn insert(&self, vma: Vma) -> Result<(), error::Error> {
        self.validate_range(vma.start(), vma.end())?;
        let mut state = self.state.irqsave_lock();
        let vmas = &mut state.vmas;
        let (start, end) = (vma.start(), vma.end());
        if Self::overlaps(vmas, start, end) {
            return Err(error::code::EEXIST);
        }
        vmas.insert(start, vma);
        Ok(())
    }

    /// Reserve a `[start, end)` VA range with `flags` at the caller-chosen
    /// address. Returns a snapshot of the inserted [`Vma`].
    /// This only registers metadata; byte-granular intervals and addresses
    /// below [`Self::mmap_min`] are allowed.
    ///
    /// # Errors
    /// - [`error::code::EINVAL`] — empty, inverted or outside the user range.
    /// - [`error::code::EEXIST`] — the range overlaps an existing VMA.
    pub fn reserve(&self, start: usize, end: usize, flags: MemFlags) -> Result<Vma, error::Error> {
        let vma = Vma::new(start, end, flags)?;
        self.insert(vma)?;
        Ok(vma)
    }

    /// Reserve a `[start, end)` VA range that maps the device memory at `phys`.
    ///
    /// The frames are not allocated here and never become this address space's
    /// property: the first touch of each page installs a leaf pointing at
    /// `phys + offset`, and teardown only removes mappings.
    ///
    /// # Errors
    /// - [`error::code::EINVAL`] — empty or inverted range, or a non-page-aligned
    ///   end/`phys`.
    /// - [`error::code::EEXIST`] — the range overlaps an existing VMA.
    pub fn reserve_device(
        &self,
        start: usize,
        end: usize,
        flags: MemFlags,
        phys: usize,
    ) -> Result<Vma, error::Error> {
        let vma = Vma::new_device(start, end, flags, phys)?;
        self.insert(vma)?;
        Ok(vma)
    }

    /// Remove and return a snapshot of the VMA whose start address equals
    /// `start`, if any. A managed user-stack or guard VMA remains reserved and
    /// returns `None`.
    pub fn remove(&self, start: usize) -> Option<Vma> {
        let mut state = self.state.irqsave_lock();
        if state.manages_vma(start) {
            return None;
        }
        state.vmas.remove(&start)
    }

    /// Grow the VMA at `start` so its `end` becomes `new_end` (`> start`).
    /// The key (`start`) is unchanged, so the node is **not** re-keyed. The
    /// grown range must not overlap the next VMA.
    ///
    /// # Errors
    /// - [`error::code::ENOENT`] — no VMA at `start`.
    /// - [`error::code::EINVAL`] — `new_end <= start`, outside the user range,
    ///   or the grown range would overlap the next VMA.
    /// - [`error::code::EBUSY`] — the target is a managed user stack or guard.
    pub fn extend_up(&self, start: usize, new_end: usize) -> Result<(), error::Error> {
        use core::ops::Bound::{Excluded, Unbounded};

        let mut state = self.state.irqsave_lock();
        let current = state.vmas.get(&start).copied().ok_or(error::code::ENOENT)?;
        if state.manages_vma(start) {
            return Err(error::code::EBUSY);
        }
        // A device range covers exactly the physical bytes it was created for;
        // growing it would claim addresses no device is known to back.
        if current.backing().is_device() {
            return Err(error::code::EINVAL);
        }
        self.validate_range(current.start(), new_end)?;
        let vmas = &mut state.vmas;
        // Reject overlap with the immediately-following VMA: its start must be
        // >= new_end. The next node's start is the BTreeMap key (free).
        if let Some((next_start, _)) = vmas.range((Excluded(start), Unbounded)).next()
            && *next_start < new_end
        {
            return Err(error::code::EINVAL);
        }
        vmas.get_mut(&start).unwrap().set_end(new_end)?;
        Ok(())
    }

    /// Merge the VMA at `left_start` with the immediately-following VMA.
    ///
    /// # Errors
    /// - [`error::code::ENOENT`] — no VMA at `left_start`, or no adjacent
    ///   right VMA.
    /// - [`error::code::EINVAL`] — flag mismatch.
    /// - [`error::code::EBUSY`] — an operand is a managed user stack or guard.
    pub fn merge_with_next(&self, left_start: usize) -> Result<(), error::Error> {
        let mut state = self.state.irqsave_lock();
        let left = state
            .vmas
            .get(&left_start)
            .copied()
            .ok_or(error::code::ENOENT)?;
        if state.manages_vma(left_start) {
            return Err(error::code::EBUSY);
        }

        let right_start = left.end();
        let left_flags = left.flags();

        let right = state
            .vmas
            .get(&right_start)
            .copied()
            .filter(|r| r.start() == right_start)
            .ok_or(error::code::ENOENT)?;
        if state.manages_vma(right_start) {
            return Err(error::code::EBUSY);
        }
        if right.flags() != left_flags {
            return Err(error::code::EINVAL);
        }
        // Backing has to line up too: two device ranges only merge when the
        // second one starts where the first one's physical memory ends.
        match (left.backing(), right.backing()) {
            (Backing::Anonymous, Backing::Anonymous) => {}
            (Backing::Device { phys: left_phys }, Backing::Device { phys: right_phys })
                if right_phys == left_phys.saturating_add(left.len()) => {}
            _ => return Err(error::code::EINVAL),
        }

        let vmas = &mut state.vmas;
        let new_end = vmas.remove(&right_start).unwrap().end();
        vmas.get_mut(&left_start).unwrap().set_end(new_end)?;
        Ok(())
    }

    /// Split the VMA at `start` into two: `[start, addr)` and `[addr, old_end)`.
    ///
    /// # Errors
    /// - [`error::code::ENOENT`] — no VMA at `start`.
    /// - [`error::code::EINVAL`] — `addr` is not strictly interior
    ///   (`<= start` or `>= old_end`).
    /// - [`error::code::EBUSY`] — the target is a managed user stack or guard.
    pub fn split_at(&self, start: usize, addr: usize) -> Result<(), error::Error> {
        let mut state = self.state.irqsave_lock();
        let current = state.vmas.get(&start).copied().ok_or(error::code::ENOENT)?;
        if state.manages_vma(start) {
            return Err(error::code::EBUSY);
        }
        let vmas = &mut state.vmas;
        let (old_end, flags) = (current.end(), current.flags());
        if addr >= old_end {
            return Err(error::code::EINVAL);
        }
        vmas.get_mut(&start).unwrap().set_end(addr)?;
        // The right fragment keeps the backing, shifted to its own first byte.
        let mut right = Vma::new(addr, old_end, flags)?;
        right.backing = current.backing().shifted(addr - start);
        vmas.insert(addr, right);
        Ok(())
    }

    /// Return a snapshot of the [`Vma`] covering `addr`, if any.
    ///
    /// Takes the lock for reading, not writing. This is the fault path's first
    /// act on an address space and it happens four times over during boot, one
    /// hart per fault; an exclusive lock here serialises four searches that
    /// never touch each other, and the probe prices that queueing inside
    /// `find-vma`. Readers share the state behind the same `RwLock` the
    /// mapping side takes for writing, so the search runs beside other
    /// searches and waits only for an actual modification.
    pub fn find_containing(&self, addr: usize) -> Option<Vma> {
        #[cfg(all(paging, target_arch = "riscv64"))]
        let state = {
            let _wait =
                crate::mm::fault_probe::Probe::begin(crate::mm::fault_probe::Stage::VmaWait);
            self.state.irqsave_read()
        };
        #[cfg(not(all(paging, target_arch = "riscv64")))]
        let state = self.state.irqsave_lock();
        let vmas = &state.vmas;
        vmas.range(..=addr)
            .next_back()
            .map(|(_, vma)| *vma)
            .filter(|vma| vma.contains(addr))
    }

    /// Demand-allocate and map a zero-filled frame for a single anonymous page.
    ///
    /// Called from the page-fault handler when a user access falls inside an
    /// anonymous VMA that has no backing physical page yet.  Allocates one
    /// order-0 frame, zeros it, registers it with the COW refcount table
    /// (refcount = 1), and installs a RW leaf for the containing VMA's flags.
    ///
    /// Returns `true` on success; `false` means OOM or another recoverable
    /// failure and the fault handler must fall through to the fatal arm.
    #[cfg(all(paging, target_arch = "riscv64"))]
    pub(crate) fn demand_zero_page(&self, fault_va: usize, vma_flags: MemFlags) -> bool {
        use crate::mm::fault_probe::{self, Probe, Stage};

        let phys = {
            let _alloc = Probe::begin(Stage::Alloc);
            match BUDDY_ALLOC.alloc_pages_phys_addr(0) {
                Some(p) => p,
                None => return false,
            }
        };

        // Zero-fill the frame through the kernel direct map (phys == virt in
        // M-mode). The clear is spelled out in `mm::zero` because the shape of
        // this loop is the difference between 512 stores and 4096.
        let dst = crate::mm::kernel_phys_to_virt(PhysicalAddress::new(phys)).into_raw() as *mut u8;
        {
            let _zero = Probe::begin(Stage::Zero);
            // SAFETY: `phys` is a freshly allocated order-0 frame, so the
            // direct map of it is one whole page this hart owns.
            unsafe { crate::mm::zero::zero_page(dst) };
        }
        if fault_probe::sampling_here() {
            // Only while measured, and only to answer one question: is the
            // clear bound by the stores or by the cold memory behind them?
            // This second pass writes lines the first one just wrote.
            let _again = Probe::begin(Stage::ZeroAgain);
            // SAFETY: same frame, same page, still this hart's.
            unsafe { crate::mm::zero::zero_page(dst) };
        }

        // Register with the COW refcount table.  Refcount starts at 1 — this
        // page is initially private to this address space.
        {
            let _cow = Probe::begin(Stage::Cow);
            cow::share_frame(phys);
        }

        // Build attributes from the VMA flags we're installing.  USER is
        // implicit for every user mapping here.
        let attrs = MemAttribute {
            flags: vma_flags | MemFlags::USER,
            memory_type: MemType::Normal(CachePolicy::WriteBack),
        };

        let page_va = fault_va & !(PageEntry::PAGE_SIZE - 1);
        let phys_addr = PhysicalAddress::new(phys);
        let virt = VirtualAddress::new(page_va);

        let result = {
            let _map = Probe::begin(Stage::Map);
            let mut state = {
                let _wait = Probe::begin(Stage::MapWait);
                self.state.irqsave_lock()
            };
            // SAFETY: we hold `state` exclusively and the address space is
            // inactive from the perspective of other CPUs.  The destination is
            // freshly-reserved (the VMA already covers it) and we're only
            // adding one leaf.
            unsafe {
                state
                    .mapper
                    .map_range(virt, phys_addr, PageEntry::PAGE_SIZE, attrs)
            }
        };

        if result.is_err() {
            // mapper.map_range failed — return the frame to the buddy pool.
            unsafe {
                cow::drop_frame_ref(phys);
                BUDDY_ALLOC.free_pages_phys_addr(phys, 0);
            }
            return false;
        }

        {
            let _flush = Probe::begin(Stage::Flush);
            crate::arch::mmu::flush_tlb_page(page_va);
        }
        true
    }

    /// Install the leaf a user fault needs, according to what backs the range.
    ///
    /// Returns `true` when the fault is repaired and the instruction can be
    /// retried, `false` when the range cannot be repaired (allocation failure,
    /// or a page table that refused the leaf) and the fault handler should fall
    /// through to the fatal arm.
    #[cfg(all(paging, target_arch = "riscv64"))]
    pub(crate) fn demand_page(&self, fault_va: usize, vma: Vma) -> bool {
        match vma.backing() {
            Backing::Anonymous => self.demand_zero_page(fault_va, vma.flags()),
            Backing::Device { .. } => self.map_device_page(fault_va, vma),
        }
    }

    /// Map the device page covering `fault_va` without allocating a frame.
    ///
    /// RISC-V takes cache attributes from the platform memory attributes rather
    /// than the PTE, so the leaf is built like any other user page; the frame's
    /// address is what makes it device memory.
    #[cfg(all(paging, target_arch = "riscv64"))]
    fn map_device_page(&self, fault_va: usize, vma: Vma) -> bool {
        let Backing::Device { phys } = vma.backing() else {
            return false;
        };
        let page_va = fault_va & !(PageEntry::PAGE_SIZE - 1);
        let frame = phys.saturating_add(page_va - vma.start());

        // A device range is already reachable, so there is no zero fill, no COW
        // registration and no frame to hand back on failure.
        let attrs = MemAttribute {
            flags: (vma.flags() | MemFlags::USER) & !MemFlags::ANONYMOUS,
            memory_type: MemType::Normal(CachePolicy::WriteBack),
        };

        let result = {
            let mut state = self.state.irqsave_lock();
            // SAFETY: the VMA already covers this page, the address space is
            // inactive from other CPUs' point of view, and the frame belongs to
            // the device rather than to any allocator.
            unsafe {
                state.mapper.map_range(
                    VirtualAddress::new(page_va),
                    PhysicalAddress::new(frame),
                    PageEntry::PAGE_SIZE,
                    attrs,
                )
            }
        };

        if result.is_err() {
            return false;
        }
        crate::arch::mmu::flush_tlb_page(page_va);
        true
    }

    /// Rewrite the access permissions of `[start, start + len)` in place
    /// (`mprotect(2)`).
    ///
    /// `access` holds only `READ`/`WRITE`/`EXECUTE` and must include `READ`
    /// whenever `WRITE` or `EXECUTE` is set (Sv39 reserves `W` without `R`).
    /// An empty `access` is `PROT_NONE`: present leaves are retracted to a
    /// bare page-aligned PFN (valid bit clear, so the slot no longer
    /// translates) instead of being dropped, keeping the frame and its
    /// contents for a later `mprotect` that restores access. The range has to
    /// be fully covered by existing VMAs; every covering VMA is split at the
    /// boundaries and then takes the new access bits while keeping the rest
    /// of its flags (backing, `USER`, `GLOBAL`, `ANONYMOUS`). Pages not yet
    /// faulted pick the new permissions up from the VMA when demand paging
    /// installs them.
    ///
    /// A frame whose COW refcount is above one (still shared with another
    /// address space) never gets `W` here, even when the caller asks for
    /// write access: the next store faults and the COW path makes the private
    /// copy.
    ///
    /// # Errors
    /// - [`error::code::EINVAL`] — misaligned start or length, empty access, or
    ///   a range outside the user window.
    /// - [`error::code::ENOMEM`] — some page of the range has no VMA.
    /// - [`error::code::EPERM`] — the range touches a device mapping or the
    ///   kernel-managed user stack.
    /// - [`error::code::EIO`] — a present leaf could not be rewritten.
    #[cfg(all(paging, target_arch = "riscv64"))]
    pub fn mprotect_range(
        &self,
        start: usize,
        len: usize,
        access: MemFlags,
    ) -> Result<(), error::Error> {
        const PAGE: usize = PageEntry::PAGE_SIZE;
        let access_only = MemFlags::READ | MemFlags::WRITE | MemFlags::EXECUTE;
        if (start | len) & (PAGE - 1) != 0 {
            return Err(error::code::EINVAL);
        }
        // READ is required only when access is granted at all; empty access
        // is PROT_NONE and valid.
        if (!access.is_empty() && !access.contains(MemFlags::READ))
            || access.difference(access_only).bits() != 0
        {
            return Err(error::code::EINVAL);
        }
        let end = start.checked_add(len).ok_or(error::code::EINVAL)?;
        self.validate_range(start, end)?;

        let mut state = self.state.irqsave_lock();

        // 1. The range must be covered from start to end, and nothing in it
        //    may be a device frame or the kernel-managed user stack.
        let mut cursor = start;
        while cursor < end {
            let Some((&key, vma)) = state.vmas.range(..=cursor).next_back() else {
                return Err(error::code::ENOMEM);
            };
            if !vma.contains(cursor) {
                return Err(error::code::ENOMEM);
            }
            if vma.backing().is_device() || state.manages_vma(key) {
                return Err(error::code::EPERM);
            }
            cursor = vma.end().min(end);
        }

        // 2. Clip the boundary VMAs so every VMA intersecting the range lies
        //    wholly inside it. Same bookkeeping as `split_at`, but under the
        //    lock this method already holds.
        let split = |state: &mut State, key: usize, addr: usize| -> Result<(), error::Error> {
            let Some(current) = state.vmas.get(&key).copied() else {
                return Err(error::code::ENOENT);
            };
            if state.manages_vma(key) {
                return Err(error::code::EBUSY);
            }
            let old_end = current.end();
            if addr >= old_end {
                return Err(error::code::EINVAL);
            }
            state.vmas.get_mut(&key).unwrap().set_end(addr)?;
            let mut right = Vma::new(addr, old_end, current.flags())?;
            right.backing = current.backing().shifted(addr - key);
            state.vmas.insert(addr, right);
            Ok(())
        };
        if let Some((&key, vma)) = state.vmas.range(..=start).next_back() {
            let (start_lt, contains) = (vma.start() < start, vma.contains(start));
            if start_lt && contains {
                split(&mut state, key, start)?;
            }
        }
        if let Some((&key, vma)) = state.vmas.range(..end).next_back() {
            let (key, end_gt) = (key, vma.end() > end);
            if end_gt {
                split(&mut state, key, end)?;
            }
        }

        // 3. Apply the new access bits to every VMA inside the range, then to
        //    the leaves that already cover its pages.
        for (_, vma) in state.vmas.range_mut(start..end) {
            let old = vma.flags();
            vma.set_flags((old & !access_only) | access);
        }
        let root = state.mapper.root_address().into_raw();
        let mut va = start;
        while va < end {
            let (want, present) = if let Some((phys, old)) = translate_root::<PageEntry>(root, va) {
                let keep = old & !access_only;
                let mut want = keep | access;
                // A shared COW frame stays read-only; the store fault that
                // follows makes the private copy.
                let frame = phys.into_raw() & !(PAGE - 1);
                if want.contains(MemFlags::WRITE) && cow::frame_is_shared(frame) {
                    want.remove(MemFlags::WRITE);
                }
                ((want != old).then_some(want), true)
            } else {
                // No valid leaf: either a page never faulted in (the slot is
                // empty and `rewrite_leaf_root` returns None) or a leaf
                // retracted by an earlier PROT_NONE that still owns its frame.
                // Restoring it needs the USER bit the retracted entry lost;
                // retracting again just rewrites the same bare PFN.
                (Some(access | MemFlags::USER), false)
            };
            if let Some(want) = want {
                match rewrite_leaf_root::<PageEntry>(root, va, want) {
                    Some(true) => {}
                    Some(false) => return Err(error::code::EIO),
                    // An empty slot is a page that has not faulted in yet.
                    // A valid leaf that failed the rewrite is a real error.
                    None if present => return Err(error::code::EIO),
                    None => {}
                }
            }
            va += PAGE;
        }
        drop(state);
        crate::arch::mmu::sync_kernel_mappings();
        Ok(())
    }

    /// Release every mapped page in `[start, start+len)`, including its VMA.
    ///
    /// Anonymous pages are walked leaf by leaf: each frame's COW refcount is
    /// dropped before the physical storage returns to the buddy pool (a frame
    /// still shared with a sibling address space is only dereferenced). A
    /// device VMA is different: its frames belong to the driver, so only the
    /// leaves and the VMA records are removed and the frames stay untouched.
    /// A range touching the kernel-managed user stack is refused because the
    /// stack layout would keep naming pages that are gone.
    #[cfg(all(paging, target_arch = "riscv64"))]
    pub(crate) fn release_range(&self, start: usize, len: usize) -> Result<(), error::Error> {
        if (start | len) & (PageEntry::PAGE_SIZE - 1) != 0 {
            return Err(error::code::EINVAL);
        }
        if len == 0 {
            return Ok(());
        }
        let end = start.checked_add(len).ok_or(error::code::EINVAL)?;
        let mut state = self.state.irqsave_lock();

        if state
            .vmas
            .range(..end)
            .any(|(&key, vma)| vma.end() > start && state.manages_vma(key))
        {
            return Err(error::code::EPERM);
        }

        // Remember, before any clipping, what part of the range each covering
        // VMA owns and whether its frames are the address space's to free.
        let segments: Vec<(usize, usize, bool)> = state
            .vmas
            .range(..end)
            .filter(|(_, vma)| vma.end() > start)
            .map(|(&key, vma)| {
                (
                    key.max(start),
                    vma.end().min(end),
                    vma.backing().is_device(),
                )
            })
            .collect();

        // Clip every VMA that intersects `[start, end)`.  A VMA that begins
        // inside the range gets split off as a right fragment; one that ends
        // inside becomes a left fragment; fully-covered ones are dropped.
        //
        // Iterate over a snapshot so we can mutate the tree while walking.
        let vmacheck: Vec<_> = state.vmas.range(..end).map(|(&k, &v)| (k, v)).collect();
        for (key, vma) in vmacheck {
            if vma.end() <= start || vma.start() >= end {
                continue;
            }
            // If the VMA starts before our range, trim it to end at `start`.
            if vma.start() < start {
                state.vmas.get_mut(&key).unwrap().set_end(start)?;
            }
            // If the VMA ends after our range, trim it to start at `end`. The
            // right fragment keeps the backing, shifted to its own first byte,
            // so a device range left behind still points at the right frame.
            if vma.end() > end {
                let mut right = Vma::new(end, vma.end(), vma.flags())?;
                right.backing = vma.backing().shifted(end - vma.start());
                state.vmas.insert(end, right);
            }
            // If the VMA is now fully inside our range (start <= vma.start()
            // and end >= vma.end()), remove it.
            let trimmed = state.vmas.get(&key).copied();
            if let Some(v) = trimmed
                && start <= v.start()
                && end >= v.end()
            {
                state.vmas.remove(&key);
            }
        }

        // Retire the PTEs segment by segment.  Anonymous frames go back to
        // buddy (or lose one COW reference); device frames stay with the
        // driver and only the leaves pointing at them are cleared.
        for (seg_start, seg_end, is_device) in segments {
            let seg_len = seg_end - seg_start;
            if seg_len == 0 {
                continue;
            }
            // SAFETY: the range is owned by this address space and no VMA
            // naming it survives; `sync_kernel_mappings` invalidates the
            // translations between clearing leaves and freeing frames.
            unsafe {
                if is_device {
                    state.mapper.unmap_range_keep_frames(
                        VirtualAddress::new(seg_start),
                        seg_len,
                        crate::arch::mmu::sync_kernel_mappings,
                    );
                } else {
                    state.mapper.release_owned_range(
                        VirtualAddress::new(seg_start),
                        seg_len,
                        crate::arch::mmu::sync_kernel_mappings,
                    );
                }
            }
        }
        Ok(())
    }

    /// Invoke `f` for every VMA in ascending start-address order.
    ///
    /// The tree lock is held for the duration of the call, so `f` must not
    /// re-enter this `AddressSpace`. Each `&Vma` is borrowed straight from
    /// the tree guard and is invalidated once the closure returns — `f` must
    /// not retain the reference.
    pub fn for_each<F: FnMut(&Vma)>(&self, mut f: F) {
        let state = self.state.irqsave_lock();
        let vmas = &state.vmas;
        for vma in vmas.values() {
            f(vma);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.state.irqsave_lock().vmas.is_empty()
    }

    pub fn count(&self) -> usize {
        self.state.irqsave_lock().vmas.len()
    }

    /// `true` if a `[start, end)` range would overlap any existing VMA.
    /// Caller holds the tree lock. `start` is the BTreeMap key
    fn overlaps(vmas: &BTreeMap<usize, Vma>, start: usize, end: usize) -> bool {
        if let Some((_, prev)) = vmas.range(..=start).next_back()
            && prev.end() > start
        {
            return true;
        }
        if vmas.range(start..end).next().is_some() {
            return true;
        }
        false
    }

    #[cfg(paging)]
    pub fn duplicate_from(&self, parent: &AddressSpace) -> Result<(), error::Error> {
        // The child inherits the parent's break verbatim: a forked program can
        // keep calling `brk` at the address it had, and neither side may
        // re-derive the base from a tree that now contains the heap.
        // Copied before the tree lock is taken so the lock order stays
        // `brk` -> `state` everywhere.
        #[cfg(all(paging, target_arch = "riscv64"))]
        {
            *self.brk.irqsave_lock() = *parent.brk.irqsave_lock();
        }
        let parent_state = parent.state.irqsave_lock();
        let parent_mapper = &parent_state.mapper;
        let parent_stack = parent_state.user_stack;

        for (&start, vma) in parent_state.vmas.iter() {
            let end = vma.end();
            let len = end - start;
            // fork copies whole pages; byte-granular tails should not exist in a
            // populated image, but guard against misaligned VMA metadata.
            if (start | len) & (PageEntry::PAGE_SIZE - 1) != 0 {
                return Err(error::code::EINVAL);
            }
            if len == 0 {
                continue;
            }
            {
                let mut state = self.state.irqsave_lock();
                if Self::overlaps(&state.vmas, start, end) {
                    return Err(error::code::EEXIST);
                }
                state.vmas.insert(start, *vma);
                // NONE-only reservations (for example stack guard pages) have
                // no accessible leaf to copy. They are metadata-only in the
                // child too; `prepare_range` must not allocate tables for them.
                if !vma
                    .flags()
                    .intersects(MemFlags::READ | MemFlags::WRITE | MemFlags::EXECUTE)
                {
                    continue;
                }
                // The mapper derives each page's permissions from the source
                // PTE; VMA flags are only the reservation's initial value.
                // SAFETY: this space is inactive and exclusively owned by the
                // caller; the destination range was just reserved and is empty.
                let mapped = match vma.backing() {
                    // A device range is shared, not copied: the child maps the
                    // same frames with the same permissions, so there is no
                    // frame to refcount and nothing to copy-on-write.
                    Backing::Device { phys } => {
                        let attrs = MemAttribute {
                            flags: (vma.flags() | MemFlags::USER) & !MemFlags::ANONYMOUS,
                            memory_type: MemType::Normal(CachePolicy::WriteBack),
                        };
                        // SAFETY: the destination range was just reserved and
                        // is empty; the source frames are device memory that
                        // outlives both address spaces.
                        unsafe {
                            state.mapper.map_range(
                                VirtualAddress::new(start),
                                PhysicalAddress::new(phys),
                                len,
                                attrs,
                            )
                        }
                    }
                    Backing::Anonymous => unsafe {
                        state.mapper.duplicate_owned_range(
                            parent_mapper,
                            VirtualAddress::new(start),
                            len,
                            || {},
                        )
                    },
                };
                if mapped.is_err() {
                    state.vmas.remove(&start);
                    return Err(error::code::ENOMEM);
                }
            }
        }

        // Copy-on-write parent reprotect (RV64 only): now that the child holds
        // a shared PFN with refcount > 1, clear WRITE from every writable
        // parent PTE so the first parent-side write also faults and triggers
        // the same copy-as-child path above.  Read-only pages (RX code, etc.)
        // are left untouched — they are never COW targets.
        //
        // Must happen AFTER clone so `duplicate_owned_range` still sees the
        // parent's live RW PTE state when computing the child's COW attributes.
        #[cfg(all(paging, target_arch = "riscv64"))]
        {
            let parent_root = parent_mapper.root_address().into_raw();
            let parent_root_copy = parent_root;
            // Explicitly drop the parent_state borrow so the per-PTE loop can
            // independently hold it via the already-captured root phys.
            drop(parent_state);
            for vma in parent.state.irqsave_lock().vmas.values() {
                let start = vma.start();
                let end = vma.end();
                let len = end - start;
                if (start | len) & (PageEntry::PAGE_SIZE - 1) != 0 || len == 0 {
                    continue;
                }
                // Device pages are shared rather than copied, so clearing `W`
                // would only deny the parent its own framebuffer writes.
                if vma.backing().is_device() {
                    continue;
                }
                for va in (start..end).step_by(PageEntry::PAGE_SIZE) {
                    if let Some((_, flags)) = translate_root::<PageEntry>(parent_root_copy, va)
                        && flags.contains(MemFlags::WRITE)
                    {
                        protect_leaf_root::<PageEntry>(
                            parent_root_copy,
                            va,
                            flags - MemFlags::WRITE,
                        );
                    }
                }
            }
            crate::arch::mmu::sync_kernel_mappings();
        }

        // Inherit the user-stack layout so the child resumes on a copied stack.
        if let Some(stack) = parent_stack {
            self.state.irqsave_lock().user_stack = Some(stack);
        }
        Ok(())
    }
}

impl core::fmt::Debug for AddressSpace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let count = self.count();
        let mut debug = f.debug_struct("AddressSpace");
        debug
            .field("vma_count", &count)
            .field("mmap_min", &self.mmap_min)
            .field("user_end", &self.user_end());
        #[cfg(paging)]
        debug.field("root_address", &self.root_address());
        debug.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    /// Build a VMA spanning `[start, end)`. Addresses are arbitrary — no
    /// alignment is imposed — so call sites pass the `end` explicitly rather
    /// than a page count.
    fn vma(start: usize, end: usize, flags: MemFlags) -> Vma {
        Vma::new(start, end, flags).unwrap()
    }

    #[test]
    fn vma_basic() {
        let v = Vma::new(0x1000, 0x3000, MemFlags::READ | MemFlags::WRITE).unwrap();
        assert_eq!(v.start(), 0x1000);
        assert_eq!(v.end(), 0x3000);
        assert_eq!(v.len(), 0x2000);
        assert!(v.flags().contains(MemFlags::READ));
        assert!(v.flags().contains(MemFlags::WRITE));
        assert!(!v.flags().contains(MemFlags::EXECUTE));
        assert!(v.contains(0x1000));
        assert!(v.contains(0x2fff));
        assert!(!v.contains(0x3000));

        // Empty range.
        assert!(Vma::new(0x1000, 0x1000, MemFlags::READ).is_err());
        // Inverted range.
        assert!(Vma::new(0x3000, 0x1000, MemFlags::READ).is_err());
        // Non-page-aligned ranges are now legal (the invariant was removed).
        assert!(Vma::new(0x1, 0x3, MemFlags::READ).is_ok());
        assert!(Vma::new(0x1000, 0x1001, MemFlags::READ).is_ok());

        // Mutators. `set_end`/`set_start`/`set_flags` validate ordering only.
        let mut v = Vma::new(0x1000, 0x3000, MemFlags::READ).unwrap();
        assert!(v.set_end(0x4000).is_ok());
        assert_eq!(v.end(), 0x4000);
        // Shrinking below `start` or to `start` is rejected.
        assert!(v.set_end(0x1000).is_err());
        // Non-page-aligned `end` is now accepted.
        assert!(v.set_end(0x4001).is_ok());
        assert_eq!(v.end(), 0x4001);
        // `set_start` keeps ordering.
        assert!(v.set_start(0x2000).is_ok());
        assert_eq!(v.start(), 0x2000);
        assert!(v.set_start(v.end()).is_err());
        // Non-page-aligned `start` is now accepted.
        assert!(v.set_start(0x2001).is_ok());
        assert_eq!(v.start(), 0x2001);
        v.set_flags(MemFlags::WRITE);
        assert!(v.flags().contains(MemFlags::WRITE));
    }

    #[test]
    fn address_space_starts_empty() {
        let aspace = AddressSpace::new().unwrap();
        assert!(aspace.is_empty());
        assert_eq!(aspace.count(), 0);
        assert_eq!(aspace.mmap_min(), MMAP_MIN_DEFAULT);
        #[cfg(paging)]
        assert_eq!(
            aspace.user_end(),
            1usize << <PageEntry as PageFormat>::VA_WINDOW_BITS
        );
        #[cfg(not(paging))]
        assert_eq!(aspace.user_end(), usize::MAX);
        assert!(aspace.find_containing(0).is_none());
        assert!(aspace.find_containing(0x1000).is_none());
    }

    #[cfg(all(paging, target_arch = "riscv64"))]
    #[test]
    fn a_device_range_maps_the_frames_it_borrows() {
        const BASE: usize = 0x2000_0000;
        const PAGE: usize = 4096;
        let frame = BUDDY_ALLOC.alloc_pages_phys_addr(0).expect("frame");
        let direct = crate::mm::kernel_phys_to_virt(PhysicalAddress::new(frame)).into_raw();

        let aspace = AddressSpace::new().unwrap();
        let vma = aspace
            .reserve_device(
                BASE,
                BASE + PAGE,
                MemFlags::READ | MemFlags::WRITE | MemFlags::USER,
                frame,
            )
            .unwrap();
        assert_eq!(vma.backing(), Backing::Device { phys: frame });

        // SAFETY: the frame came from the buddy allocator a line ago and is not
        // reachable through any other mapping.
        unsafe { core::ptr::write_bytes(direct as *mut u8, 0xa5, PAGE) };
        assert!(aspace.demand_page(BASE + 0x40, vma));

        let (mapped, flags) =
            translate_root::<PageEntry>(aspace.root_address().into_raw(), BASE + 0x40)
                .expect("leaf");
        assert_eq!(mapped.into_raw(), frame + 0x40);
        assert!(flags.contains(MemFlags::USER));
        assert!(flags.contains(MemFlags::WRITE));
        // The mapping points at the frame itself: no copy was made.
        // SAFETY: the frame is still owned by the test.
        assert_eq!(unsafe { (direct as *const u8).read() }, 0xa5);

        // Teardown clears the leaf and drops the VMA, but never frees a frame
        // the address space does not own: the pixels stay intact.
        assert_eq!(aspace.release_range(BASE, PAGE), Ok(()));
        assert!(
            translate_root::<PageEntry>(aspace.root_address().into_raw(), BASE + 0x40).is_none()
        );
        assert!(aspace.find_containing(BASE + 0x40).is_none());
        // SAFETY: the test still owns the frame and nothing maps it any more.
        assert_eq!(unsafe { (direct as *const u8).read() }, 0xa5);

        // SAFETY: nothing maps the frame any more; the test still owns it.
        unsafe { BUDDY_ALLOC.free_pages_phys_addr(frame, 0) };
    }

    #[cfg(paging)]
    #[test]
    fn splitting_a_device_range_shifts_its_physical_base() {
        const BASE: usize = 0x2000_0000;
        const PAGE: usize = 4096;
        const DEVICE: usize = 0x8100_0000;
        let aspace = AddressSpace::new().unwrap();
        aspace
            .reserve_device(
                BASE,
                BASE + 4 * PAGE,
                MemFlags::READ | MemFlags::USER,
                DEVICE,
            )
            .unwrap();

        aspace.split_at(BASE, BASE + PAGE).unwrap();
        let right = aspace.find_containing(BASE + 2 * PAGE).unwrap();
        assert_eq!(
            right.backing(),
            Backing::Device {
                phys: DEVICE + PAGE
            }
        );
    }

    #[cfg(all(paging, target_arch = "riscv64"))]
    #[test]
    fn mprotect_prot_none_retracts_and_restores_anonymous_pages() {
        const BASE: usize = 0x1000_0000;
        const PAGE: usize = PageEntry::PAGE_SIZE;
        let aspace = AddressSpace::new().unwrap();
        let vma = aspace
            .reserve(
                BASE,
                BASE + 2 * PAGE,
                MemFlags::READ | MemFlags::WRITE | MemFlags::ANONYMOUS,
            )
            .unwrap();
        assert!(aspace.demand_page(BASE, vma));
        assert!(aspace.demand_page(BASE + PAGE, vma));

        let root = aspace.root_address().into_raw();
        let (phys, flags) = translate_root::<PageEntry>(root, BASE).unwrap();
        assert!(flags.contains(MemFlags::READ | MemFlags::WRITE | MemFlags::USER));
        let frame = phys.into_raw() & !(PAGE - 1);
        // SAFETY: kernel direct map of a frame this space owns.
        unsafe {
            let direct =
                crate::mm::kernel_phys_to_virt(PhysicalAddress::new(frame)).into_raw() as *mut u8;
            core::ptr::write(direct, 0x5a);
        }

        // PROT_NONE retracts both leaves but keeps the frames.
        aspace
            .mprotect_range(BASE, 2 * PAGE, MemFlags::empty())
            .unwrap();
        let access = MemFlags::READ | MemFlags::WRITE | MemFlags::EXECUTE;
        assert_eq!(
            aspace.find_containing(BASE).unwrap().flags() & access,
            MemFlags::empty()
        );
        assert!(translate_root::<PageEntry>(root, BASE).is_none());
        assert!(translate_root::<PageEntry>(root, BASE + PAGE).is_none());
        // Re-applying PROT_NONE is idempotent.
        aspace
            .mprotect_range(BASE, 2 * PAGE, MemFlags::empty())
            .unwrap();

        // Grant RW back to the first page only: same frame, contents intact.
        aspace
            .mprotect_range(BASE, PAGE, MemFlags::READ | MemFlags::WRITE)
            .unwrap();
        let (restored, restored_flags) = translate_root::<PageEntry>(root, BASE).unwrap();
        assert_eq!(restored.into_raw() & !(PAGE - 1), frame);
        assert!(restored_flags.contains(MemFlags::READ | MemFlags::WRITE | MemFlags::USER));
        // SAFETY: the frame is mapped back at BASE and we read through the
        // direct map.
        assert_eq!(
            unsafe {
                *(crate::mm::kernel_phys_to_virt(PhysicalAddress::new(frame)).into_raw()
                    as *const u8)
            },
            0x5a
        );
        // The second page is still retracted.
        assert!(translate_root::<PageEntry>(root, BASE + PAGE).is_none());

        // Releasing a retracted page must still free its frame and drop the VMA.
        aspace.release_range(BASE, 2 * PAGE).unwrap();
        assert!(aspace.find_containing(BASE).is_none());
        assert!(translate_root::<PageEntry>(root, BASE + PAGE).is_none());
    }

    #[cfg(paging)]
    #[test]
    fn fork_duplicate_preserves_live_segment_permissions() {
        const BASE: usize = 0x1000_0000;
        let parent = AddressSpace::new().unwrap();
        parent
            .load_image_range(
                BASE,
                PageEntry::PAGE_SIZE,
                MemFlags::READ | MemFlags::WRITE | MemFlags::USER,
            )
            .unwrap();
        // The loader reprotects text after inserting the reservation; the VMA
        // flags now mirror the narrowing instead of keeping the initial RW.
        parent
            .protect_image(
                BASE,
                PageEntry::PAGE_SIZE,
                MemFlags::READ | MemFlags::EXECUTE | MemFlags::USER,
            )
            .unwrap();

        assert_eq!(
            parent.find_containing(BASE).unwrap().flags(),
            MemFlags::READ | MemFlags::EXECUTE | MemFlags::USER
        );

        let child = AddressSpace::new().unwrap();
        child.duplicate_from(&parent).unwrap();
        let parent_root = parent.root_address().into_raw();
        let child_root = child.root_address().into_raw();
        #[cfg(target_arch = "riscv64")]
        {
            let (_, parent_flags) = translate_root::<PageEntry>(parent_root, BASE).unwrap();
            let (_, child_flags) = translate_root::<PageEntry>(child_root, BASE).unwrap();
            assert!(parent_flags.contains(MemFlags::EXECUTE));
            assert_eq!(child_flags, parent_flags);
        }
        #[cfg(not(target_arch = "riscv64"))]
        {
            let state = child.state.irqsave_lock();
            let entry = state.mapper.leaf_descriptor(BASE).unwrap();
            assert_eq!(
                <PageEntry as PageFormat>::entry_flags(entry),
                MemFlags::READ | MemFlags::EXECUTE | MemFlags::USER
            );
        }
    }

    // Compares against the published kernel root, which RV64 never creates.
    #[cfg(all(paging, not(target_arch = "riscv64")))]
    #[test]
    fn address_space_roots_are_private_and_empty() {
        use crate::mm::{kernel_phys_to_virt, kernel_space::KernelAddressSpace};
        // The TTBR probe is AArch64-only; RV64 paging root switching goes
        // through `satp` and the rest of this test is arch-neutral.
        #[cfg(target_arch = "aarch64")]
        use aarch64_cpu::registers::{TTBR0_EL1, TTBR1_EL1};
        #[cfg(target_arch = "aarch64")]
        use tock_registers::interfaces::Readable;

        #[cfg(target_arch = "aarch64")]
        let before = (TTBR0_EL1.get(), TTBR1_EL1.get());
        let first = AddressSpace::new().unwrap();
        let second = AddressSpace::new().unwrap();
        assert_ne!(first.root_address(), second.root_address());
        let kernel_root = KernelAddressSpace::get().unwrap().root_address();
        for space in [&first, &second] {
            let root = space.root_address();
            assert_ne!(root, kernel_root);
            assert_eq!(root.into_raw() % PageEntry::PAGE_SIZE, 0);
            let ptr = kernel_phys_to_virt(root).into_raw() as *const u8;
            // SAFETY: this space owns a live, inactive root accessible via the
            // kernel direct map. No operation in this test changes the table.
            let bytes = unsafe { core::slice::from_raw_parts(ptr, PageEntry::PAGE_SIZE) };
            assert!(bytes.iter().all(|byte| *byte == 0));
        }
        #[cfg(target_arch = "aarch64")]
        assert_eq!((TTBR0_EL1.get(), TTBR1_EL1.get()), before);
    }

    // RV64 has no uninitialised first-fit pool to probe: its frames come from
    // the buddy heap, which is always up by the time a space is created.
    #[cfg(all(paging, not(target_arch = "riscv64")))]
    #[test]
    fn address_space_creation_reports_missing_root_frame() {
        static EMPTY: FirstFitFrameAllocator = FirstFitFrameAllocator::new();
        assert_eq!(
            AddressSpace::new_with_allocator(&EMPTY).unwrap_err(),
            error::code::ENOMEM,
        );
        assert!(EMPTY.usage().is_none());
    }

    #[test]
    fn address_space_explicit_low_addresses_ignore_mmap_min() {
        let space = AddressSpace::new().unwrap();
        assert!(space.mmap_min() > 2);
        let flags = MemFlags::READ | MemFlags::GLOBAL;
        let first = space.reserve(0, 1, flags).unwrap();
        space
            .insert(Vma::new(1, 2, MemFlags::WRITE).unwrap())
            .unwrap();
        assert_eq!(first.flags(), flags);
        assert_eq!(space.find_containing(0), Some(first));
        assert_eq!(space.count(), 2);
    }

    #[test]
    fn address_space_upper_bound_is_exclusive() {
        let space = AddressSpace::new().unwrap();
        let end = space.user_end();
        let last = space.reserve(end - 1, end, MemFlags::READ).unwrap();
        assert_eq!(space.find_containing(end - 1), Some(last));
        assert!(space.find_containing(end).is_none());
        assert!(space.remove(end).is_none());
        assert_eq!(
            space.reserve(end, end.saturating_add(1), MemFlags::READ),
            Err(error::code::EINVAL),
        );
        #[cfg(paging)]
        {
            assert_eq!(
                space.reserve(end - 1, end + 1, MemFlags::READ),
                Err(error::code::EINVAL),
            );
            assert_eq!(space.extend_up(end - 1, end + 1), Err(error::code::EINVAL));
        }
        assert_eq!(space.count(), 1);
        assert_eq!(space.find_containing(end - 1), Some(last));
    }

    #[test]
    fn address_space_missing_extreme_keys_do_not_overflow() {
        let space = AddressSpace::new().unwrap();
        assert_eq!(space.extend_up(usize::MAX, 0), Err(error::code::ENOENT));
        assert_eq!(space.merge_with_next(usize::MAX), Err(error::code::ENOENT));
        assert_eq!(space.split_at(usize::MAX, 0), Err(error::code::ENOENT));
        assert!(space.find_containing(usize::MAX).is_none());
        assert!(space.remove(usize::MAX).is_none());
        assert_eq!(
            space.reserve(usize::MAX, 0, MemFlags::READ),
            Err(error::code::EINVAL)
        );
        assert!(space.is_empty());
    }

    // The kernel window begins at KERNEL_VIRT_OFFSET, which is zero on RV64
    // (M-mode identity map): there is no separate high-half kernel interval to
    // reject, so this scenario only exists on boards with a split layout.
    #[cfg(all(paging, not(target_arch = "riscv64")))]
    #[test]
    fn address_space_rejects_kernel_intervals_without_restricting_vma() {
        let space = AddressSpace::new().unwrap();
        let existing = space.reserve(0x1000, 0x2000, MemFlags::READ).unwrap();
        let start = crate::mm::KERNEL_VIRT_OFFSET;
        let kernel_vma = Vma::new(start, start + 1, MemFlags::READ).unwrap();
        assert_eq!(space.insert(kernel_vma), Err(error::code::EINVAL));
        assert_eq!(
            space.reserve(start, start + 1, MemFlags::READ),
            Err(error::code::EINVAL)
        );
        let end = space.user_end();
        assert_eq!(
            space.insert(Vma::new(end - 1, end + 1, MemFlags::READ).unwrap()),
            Err(error::code::EINVAL),
        );
        assert_eq!(space.count(), 1);
        assert_eq!(space.find_containing(0x1000), Some(existing));
    }

    #[test]
    fn address_space_split_merge_preserves_boundary_and_flags() {
        let space = AddressSpace::new().unwrap();
        let end = space.user_end();
        let flags = MemFlags::WRITE | MemFlags::GLOBAL;
        let original = space.reserve(end - 3, end, flags).unwrap();
        space.split_at(end - 3, end - 2).unwrap();
        assert_eq!(space.count(), 2);
        assert_eq!(space.find_containing(end - 3).unwrap().flags(), flags);
        assert_eq!(space.find_containing(end - 1).unwrap().flags(), flags);
        space.merge_with_next(end - 3).unwrap();
        assert_eq!(space.count(), 1);
        assert_eq!(space.find_containing(end - 1), Some(original));
    }

    #[test]
    fn address_space_insert_find() {
        let aspace = AddressSpace::new().unwrap();
        aspace.insert(vma(0x0000, 0x2000, MemFlags::READ)).unwrap();
        aspace
            .insert(vma(0x5000, 0x6000, MemFlags::READ | MemFlags::WRITE))
            .unwrap();
        aspace
            .insert(vma(0x9000, 0xc000, MemFlags::READ | MemFlags::EXECUTE))
            .unwrap();
        assert_eq!(aspace.count(), 3);

        assert_eq!(aspace.find_containing(0x0).unwrap().start(), 0x0000);
        assert_eq!(aspace.find_containing(0x1fff).unwrap().start(), 0x0000);
        assert_eq!(aspace.find_containing(0x5000).unwrap().start(), 0x5000);
        assert_eq!(aspace.find_containing(0xbfff).unwrap().start(), 0x9000);

        // A gap between VMAs returns None.
        assert!(aspace.find_containing(0x4000).is_none());
        // Just past the last VMA returns None.
        assert!(aspace.find_containing(0xc000).is_none());
    }

    #[test]
    fn address_space_rejects_overlap() {
        let aspace = AddressSpace::new().unwrap();
        aspace
            .insert(vma(0x10000, 0x14000, MemFlags::READ))
            .unwrap();

        // Shares a start -> overlap -> EEXIST.
        let dup = vma(0x10000, 0x11000, MemFlags::READ);
        assert_eq!(aspace.insert(dup), Err(error::code::EEXIST));
        // Begins inside the existing VMA -> overlap.
        assert!(aspace
            .insert(vma(0x11000, 0x12000, MemFlags::READ))
            .is_err());
        // Begins before and extends into the existing VMA -> overlap.
        assert!(aspace.insert(vma(0xf000, 0x13000, MemFlags::READ)).is_err());
        // Adjacent (not overlapping) is fine.
        aspace
            .insert(vma(0x14000, 0x15000, MemFlags::READ))
            .unwrap();

        assert_eq!(aspace.count(), 2);
    }

    #[test]
    fn address_space_remove() {
        let aspace = AddressSpace::new().unwrap();
        aspace
            .insert(vma(0x20000, 0x28000, MemFlags::READ))
            .unwrap();
        aspace
            .insert(vma(0x28000, 0x30000, MemFlags::WRITE))
            .unwrap();

        let removed = aspace.remove(0x20000);
        assert_eq!(removed.map(|v| v.start()), Some(0x20000));
        assert_eq!(aspace.count(), 1);
        assert!(aspace.find_containing(0x20000).is_none());
        assert_eq!(aspace.find_containing(0x28000).unwrap().start(), 0x28000);

        // Removing a missing start is a no-op.
        assert!(aspace.remove(0xdeadb000).is_none());
        assert_eq!(aspace.count(), 1);
    }

    #[test]
    fn address_space_for_each() {
        let aspace = AddressSpace::new().unwrap();
        aspace
            .insert(vma(0x30000, 0x31000, MemFlags::READ))
            .unwrap();
        aspace
            .insert(vma(0x10000, 0x11000, MemFlags::READ))
            .unwrap();
        aspace
            .insert(vma(0x20000, 0x21000, MemFlags::READ))
            .unwrap();

        let mut starts = alloc::vec::Vec::new();
        aspace.for_each(|v| starts.push(v.start()));
        assert_eq!(starts, alloc::vec![0x10000, 0x20000, 0x30000]);
    }

    #[test]
    fn address_space_reserve_basic() {
        let aspace = AddressSpace::new().unwrap();
        let v = aspace
            .reserve(0x1000, 0x3000, MemFlags::READ | MemFlags::WRITE)
            .unwrap();
        let (vs, ve, vf) = (v.start(), v.end(), v.flags());
        assert_eq!(vs, 0x1000);
        assert_eq!(ve, 0x3000);
        assert!(vf.contains(MemFlags::READ));
        assert!(vf.contains(MemFlags::WRITE));
        assert!(!vf.contains(MemFlags::EXECUTE));
        assert_eq!(aspace.count(), 1);
        // The reserved range is findable as a VMA.
        assert_eq!(aspace.find_containing(vs).unwrap().start(), vs);
    }

    #[test]
    fn address_space_reserve_fits_between() {
        let aspace = AddressSpace::new().unwrap();
        // Two occupying VMAs; a free gap sits between them.
        aspace.insert(vma(0x1000, 0x2000, MemFlags::READ)).unwrap();
        aspace.insert(vma(0x3000, 0x4000, MemFlags::READ)).unwrap();
        // Reserve exactly the gap [0x2000, 0x3000).
        let v = aspace.reserve(0x2000, 0x3000, MemFlags::READ).unwrap();
        let (vs, ve, _) = (v.start(), v.end(), v.flags());
        assert_eq!(vs, 0x2000);
        assert_eq!(ve, 0x3000);
        assert_eq!(aspace.count(), 3);
        // All three ranges are independently findable, no overlap.
        assert_eq!(aspace.find_containing(0x1000).unwrap().start(), 0x1000);
        assert_eq!(aspace.find_containing(0x2000).unwrap().start(), 0x2000);
        assert_eq!(aspace.find_containing(0x3000).unwrap().start(), 0x3000);
    }

    #[test]
    fn address_space_reserve_rejects_empty_range() {
        let aspace = AddressSpace::new().unwrap();
        // `start >= end` is rejected by `Vma::new` as EINVAL.
        assert_eq!(
            aspace.reserve(0x1000, 0x1000, MemFlags::READ).err(),
            Some(error::code::EINVAL)
        );
        // Inverted range likewise.
        assert_eq!(
            aspace.reserve(0x3000, 0x1000, MemFlags::READ).err(),
            Some(error::code::EINVAL)
        );
        assert!(aspace.is_empty());
    }

    #[test]
    fn address_space_reserve_rejects_overlap() {
        let aspace = AddressSpace::new().unwrap();
        aspace.reserve(0x1000, 0x2000, MemFlags::READ).unwrap();
        // Overlapping range → EEXIST.
        assert_eq!(
            aspace.reserve(0x1500, 0x2500, MemFlags::READ).err(),
            Some(error::code::EEXIST)
        );
        assert_eq!(aspace.count(), 1);
    }

    #[test]
    fn address_space_reserve_then_remove() {
        let aspace = AddressSpace::new().unwrap();
        let v = aspace.reserve(0x1000, 0x2000, MemFlags::READ).unwrap();
        let first_start = v.start();
        assert_eq!(aspace.count(), 1);

        aspace.remove(first_start);
        assert!(aspace.is_empty());

        // Re-reserve the same range → succeeds at the same address.
        let v2 = aspace.reserve(0x1000, 0x2000, MemFlags::READ).unwrap();
        assert_eq!(v2.start(), first_start);
        assert_eq!(aspace.count(), 1);
    }

    #[test]
    fn address_space_extend_up_grows_unbacked() {
        let aspace = AddressSpace::new().unwrap();
        let v = aspace
            .reserve(0x1000, 0x2000, MemFlags::READ | MemFlags::WRITE)
            .unwrap();
        let (vs, ve, _) = (v.start(), v.end(), v.flags());
        // Grow; key (start) unchanged, count unchanged.
        let new_end = ve + 0x1000;
        aspace.extend_up(vs, new_end).unwrap();
        // `v` is a stale snapshot; re-lookup to see the grown end.
        let ve2 = aspace.find_containing(vs).unwrap().end();
        assert_eq!(ve2, new_end);
        assert_eq!(aspace.count(), 1);
        // The grown range is findable.
        assert_eq!(aspace.find_containing(new_end - 1).unwrap().start(), vs);
        // No new node was added.
        assert_eq!(aspace.count(), 1);
        aspace.remove(vs);
    }

    #[test]
    fn address_space_extend_up_rejects_overlap() {
        let aspace = AddressSpace::new().unwrap();
        let a = aspace.reserve(0x1000, 0x2000, MemFlags::READ).unwrap();
        let (as_, ae, _) = (a.start(), a.end(), a.flags());
        // Place a second VMA right after `a`.
        let b = aspace.reserve(0x2000, 0x3000, MemFlags::READ).unwrap();
        let (bs, _, _) = (b.start(), b.end(), b.flags());
        assert_eq!(bs, ae); // adjacent
                            // Extending `a` into `b` must fail.
        assert_eq!(aspace.extend_up(as_, bs + 1), Err(error::code::EINVAL));
        // `a` is unchanged on failure.
        assert_eq!(aspace.find_containing(as_).unwrap().end(), ae);
        aspace.remove(as_);
        aspace.remove(bs);
    }

    #[test]
    fn address_space_merge_with_next_same_flags() {
        let aspace = AddressSpace::new().unwrap();
        // Two adjacent same-flag VMAs.
        let a = aspace.reserve(0x1000, 0x2000, MemFlags::READ).unwrap();
        let (as_, ae, _) = (a.start(), a.end(), a.flags());
        let b = aspace.reserve(0x2000, 0x3000, MemFlags::READ).unwrap();
        let (bs, be, _) = (b.start(), b.end(), b.flags());
        assert_eq!(bs, ae); // adjacency
        assert_eq!(aspace.count(), 2);

        aspace.merge_with_next(as_).unwrap();
        // One VMA now spans both; count drops by 1.
        assert_eq!(aspace.count(), 1);
        let m = aspace.find_containing(as_).unwrap();
        assert_eq!(m.start(), as_);
        assert_eq!(m.end(), be); // merged end == right's old end
                                 // The right VMA's start is no longer a separate node.
        assert!(aspace.find_containing(bs).is_none_or(|n| n.start() == as_));
        aspace.remove(as_);
    }

    #[test]
    fn address_space_merge_with_next_rejects_flag_mismatch() {
        let aspace = AddressSpace::new().unwrap();
        let a = aspace.reserve(0x1000, 0x2000, MemFlags::READ).unwrap();
        let (as_, _, _) = (a.start(), a.end(), a.flags());
        let b = aspace.reserve(0x2000, 0x3000, MemFlags::WRITE).unwrap();
        let (bs, _, _) = (b.start(), b.end(), b.flags());
        assert_eq!(aspace.merge_with_next(as_), Err(error::code::EINVAL));
        // Both VMAs intact on failure.
        assert_eq!(aspace.count(), 2);
        assert!(aspace.find_containing(bs).is_some());
        aspace.remove(as_);
        aspace.remove(bs);
    }

    #[test]
    fn address_space_merge_with_next_rejects_gap() {
        let aspace = AddressSpace::new().unwrap();
        // Two VMAs with a gap between them.
        aspace
            .insert(vma(0x10000, 0x11000, MemFlags::READ))
            .unwrap();
        aspace
            .insert(vma(0x20000, 0x21000, MemFlags::READ))
            .unwrap();
        // 0x11000 != 0x20000 → not adjacent.
        assert_eq!(aspace.merge_with_next(0x10000), Err(error::code::ENOENT));
        assert_eq!(aspace.count(), 2);
        aspace.remove(0x10000);
        aspace.remove(0x20000);
    }

    #[test]
    fn address_space_split_at_interior() {
        let aspace = AddressSpace::new().unwrap();
        let v = aspace.reserve(0x1000, 0x5000, MemFlags::READ).unwrap();
        let (vs, ve, vf) = (v.start(), v.end(), v.flags());
        let split = vs + 0x2000;
        aspace.split_at(vs, split).unwrap();
        // Two VMAs now; left shrunk to [vs, split), right [split, ve).
        assert_eq!(aspace.count(), 2);
        let l = aspace.find_containing(vs).unwrap();
        assert_eq!(l.start(), vs);
        assert_eq!(l.end(), split);
        assert_eq!(l.flags(), vf);
        let r = aspace.find_containing(split).unwrap();
        assert_eq!(r.start(), split);
        assert_eq!(r.end(), ve);
        assert_eq!(r.flags(), vf);
        // The boundary: just left of `split` is the left VMA.
        assert_eq!(aspace.find_containing(split - 1).unwrap().start(), vs);
        aspace.remove(vs);
        aspace.remove(split);
    }

    #[test]
    fn address_space_split_at_rejects_boundary() {
        let aspace = AddressSpace::new().unwrap();
        let v = aspace.reserve(0x1000, 0x3000, MemFlags::READ).unwrap();
        let (vs, ve, _) = (v.start(), v.end(), v.flags());
        // `addr == start` or `addr == end` are not interior.
        assert_eq!(aspace.split_at(vs, vs), Err(error::code::EINVAL));
        assert_eq!(aspace.split_at(vs, ve), Err(error::code::EINVAL));
        // A non-page-aligned but strictly-interior `addr` is now valid.
        aspace.split_at(vs, vs + 1).unwrap();
        assert_eq!(aspace.count(), 2);
        aspace.remove(vs);
        aspace.remove(vs + 1);
    }
}
