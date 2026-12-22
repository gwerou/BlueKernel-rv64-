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

//! The program break (`brk(2)`) as an ordinary anonymous VMA.
//!
//! A Linux program's heap is not a special kind of memory: it is one anonymous
//! read/write reservation that starts where the loaded image ends and moves its
//! upper bound on every `brk`. Modelling it that way means the fault path,
//! `fork`, COW and teardown need no new code — growing the heap only reshapes a
//! `Vma`, and shrinking reuses the same range-release path `munmap` takes, so
//! the pages really go back to the frame pool instead of lingering until the
//! process exits.
//!
//! Two details are worth calling out because they are where a naive version
//! breaks:
//!
//! * The base is **discovered once** and then sticky. Recomputing it from the
//!   VMA tree later would pick up the heap itself (and anything a program
//!   mapped above it), so a later `brk(base)` would stop shrinking and start
//!   growing. The state lives next to the tree it describes and is copied by
//!   `fork` along with it.
//! * The break itself is byte granular, as the syscall contract says: the
//!   kernel rounds **the reservation** up to a page but reports the value the
//!   program asked for. A libc that grows its arena one `malloc` at a time
//!   therefore never observes a break it did not request.

use core::cmp::Ordering;

use super::AddressSpace;
use crate::{
    arch::page::PageEntry,
    error,
    mm::{paging::PageFormat, MemFlags},
};

/// Program-break bookkeeping for one address space.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Brk {
    /// Page-aligned start of the heap reservation; `0` means "not established
    /// yet". A real heap never starts at 0, so `0` is unambiguous.
    base: usize,
    /// The break as last reported to the program: byte granular, exactly the
    /// value `brk(2)` handed back.
    current: usize,
}

impl Brk {
    /// No heap has been asked for yet.
    pub(super) const UNSET: Self = Self {
        base: 0,
        current: 0,
    };

    /// `true` once [`Brk::base`] has been discovered.
    pub(super) fn is_set(self) -> bool {
        self.base != 0
    }
}

impl AddressSpace {
    /// `brk(2)`: move the program break to `new_end` and return the break the
    /// caller now owns, or an errno.
    ///
    /// `new_end == 0` is the pure query form and changes nothing. A value below
    /// the initial break is refused with `EINVAL`: that memory belongs to the
    /// image, and Linux refuses the same move for the same reason.
    ///
    /// Growth first extends the existing heap VMA and only creates it when the
    /// break has been shrunk back to its base. A neighbour that already owns
    /// the next page (`mmap` placed something there) surfaces as `ENOMEM`,
    /// which is the only answer a program can act on.
    ///
    /// # Errors
    /// - [`error::code::EINVAL`] — `new_end` below the initial break, or
    ///   outside the user window.
    /// - [`error::code::ENOMEM`] — the range above the break belongs to another
    ///   mapping.
    pub fn brk(&self, new_end: usize) -> Result<usize, error::Error> {
        let page = PageEntry::PAGE_SIZE;
        let mut brk = self.brk.irqsave_lock();
        if !brk.is_set() {
            // The break is discovered once and then stays put; the tree scan
            // below only ever runs for the first `brk` of a process.
            let base = self.initial_brk();
            brk.base = base;
            brk.current = base;
        }
        let base = brk.base;
        let current = brk.current;
        if new_end == 0 {
            return Ok(current);
        }
        // Guard both ends before rounding: the window bound keeps
        // `next_multiple_of` from overflowing on a hostile argument, and the
        // base keeps the break out of the image.
        if new_end < base || new_end >= self.user_end() {
            return Err(error::code::EINVAL);
        }
        let want = new_end.next_multiple_of(page);
        let have = current.next_multiple_of(page);
        match want.cmp(&have) {
            Ordering::Greater => {
                // Extending an existing reservation is the common path; the
                // reservation itself is only re-created after a shrink took it
                // all the way back to the base.
                let exists = self.state.irqsave_lock().vmas.contains_key(&base);
                let grown = if exists {
                    self.extend_up(base, want)
                } else {
                    self.reserve(
                        base,
                        want,
                        MemFlags::READ | MemFlags::WRITE | MemFlags::ANONYMOUS,
                    )
                    .map(|_| ())
                };
                // A neighbour in the way is address-space pressure, not a bad
                // argument: report it the way Linux does.
                grown.map_err(|e| {
                    if e == error::code::EINVAL {
                        error::code::ENOMEM
                    } else {
                        e
                    }
                })?;
            }
            Ordering::Less => {
                // Shrink: hand the pages above the new break back. Anything the
                // program left in them is gone, exactly as on Linux.
                self.release_range(want, have - want)?;
            }
            Ordering::Equal => {}
        }
        brk.current = new_end;
        Ok(new_end)
    }

    /// Place the initial break after the last VMA that is not the user stack.
    ///
    /// The image sits below the stack and below anything `mmap` placed, and the
    /// stack is kernel-managed (so it is skipped rather than sampled), which
    /// makes "highest ordinary VMA" the same answer the ELF loader would give.
    /// A space with no ordinary VMA at all — only reachable from a unit test —
    /// falls back to the mapping floor.
    fn initial_brk(&self) -> usize {
        let page = PageEntry::PAGE_SIZE;
        let state = self.state.irqsave_lock();
        let mut top = self.mmap_min;
        for (&start, vma) in state.vmas.iter() {
            if state.manages_vma(start) {
                continue;
            }
            top = top.max(vma.end());
        }
        top.next_multiple_of(page)
    }
}

#[cfg(test)]
mod tests {
    use super::AddressSpace;
    use crate::{
        arch::page::PageEntry,
        error,
        mm::{paging::PageFormat, MemFlags},
    };
    use blueos_test_macro::test;

    const PAGE: usize = PageEntry::PAGE_SIZE;

    /// An image ending mid-page: the base must round **up**, so the heap never
    /// overlaps the last partial page the loader mapped.
    const IMAGE_START: usize = 0x1000_0000;
    const IMAGE_END: usize = 0x1002_0800;
    const BASE: usize = 0x1002_1000;

    fn space_with_image() -> AddressSpace {
        let aspace = AddressSpace::new().unwrap();
        aspace
            .reserve(IMAGE_START, IMAGE_END, MemFlags::READ | MemFlags::EXECUTE)
            .unwrap();
        aspace
    }

    #[test]
    fn base_sits_after_the_image_and_the_break_stays_byte_granular() {
        let aspace = space_with_image();
        assert_eq!(aspace.brk(0).unwrap(), BASE);

        // One byte past the base asks for the first page and nothing more: the
        // reservation rounds up, the reported break does not.
        assert_eq!(aspace.brk(BASE + 1).unwrap(), BASE + 1);
        let heap = aspace.find_containing(BASE).unwrap();
        assert_eq!((heap.start(), heap.end()), (BASE, BASE + PAGE));
        assert!(heap.flags().contains(MemFlags::WRITE | MemFlags::ANONYMOUS));

        // Moving inside the same page is a pure bookkeeping change.
        assert_eq!(aspace.brk(BASE + 0x800).unwrap(), BASE + 0x800);
        assert_eq!(aspace.find_containing(BASE).unwrap().end(), BASE + PAGE);
    }

    #[test]
    fn growth_extends_one_vma_and_shrinking_hands_pages_back() {
        let aspace = space_with_image();
        aspace.brk(BASE).unwrap();
        aspace.brk(BASE + 3 * PAGE).unwrap();
        assert_eq!(aspace.find_containing(BASE).unwrap().end(), BASE + 3 * PAGE);

        // The break is not page aligned after this, but the release is: the
        // page holding the new break survives.
        aspace.brk(BASE + 2 * PAGE + 1).unwrap();
        assert_eq!(aspace.find_containing(BASE).unwrap().end(), BASE + 3 * PAGE);
        aspace.brk(BASE + PAGE).unwrap();
        assert_eq!(aspace.find_containing(BASE).unwrap().end(), BASE + 2 * PAGE);
        assert!(aspace.find_containing(BASE + 2 * PAGE).is_none());

        // All the way back to the base drops the reservation entirely, and the
        // next growth has to create it again.
        aspace.brk(BASE).unwrap();
        assert!(aspace.find_containing(BASE).is_none());
        aspace.brk(BASE + PAGE).unwrap();
        assert_eq!(
            aspace.find_containing(BASE).unwrap().flags() & MemFlags::WRITE,
            MemFlags::WRITE
        );

        // Below the base is the image: refused, not silently accepted.
        assert_eq!(aspace.brk(IMAGE_END - PAGE), Err(error::code::EINVAL));
    }

    #[test]
    fn a_neighbour_above_the_break_turns_growth_into_enomem() {
        let aspace = space_with_image();
        let base = aspace.brk(0).unwrap();
        // Someone else claims the page above the heap: `mmap` does this in a
        // real process, and the break must not overwrite it.
        aspace
            .reserve(
                base + PAGE,
                base + 2 * PAGE,
                MemFlags::READ | MemFlags::WRITE,
            )
            .unwrap();
        // Filling up to the neighbour is fine...
        assert_eq!(aspace.brk(base + PAGE).unwrap(), base + PAGE);
        // ...but the page after it is not ours to take.
        assert_eq!(aspace.brk(base + 2 * PAGE), Err(error::code::ENOMEM));
        assert_eq!(aspace.brk(0).unwrap(), base + PAGE);
    }
}
