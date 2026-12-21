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

//! Initial user-stack backing and layout for inactive address spaces.

use super::{AddressSpace, AddressSpaceState, PageEntry, Vma};
use crate::{
    error,
    mm::{
        kernel_phys_to_virt,
        paging::{
            mapper::{FrameInit, PageMapper},
            FrameAllocator, PageFormat,
        },
        CachePolicy, MemAttribute, MemFlags, MemType, VirtualAddress,
    },
};
use alloc::{collections::BTreeMap, vec::Vec};

/// A snapshot of an initial user stack's virtual layout.
///
/// This value does not own pages or keep the address space alive. The owner
/// must remain live while the stack is used. Its table is still inactive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UserStackLayout {
    guard_start: usize,
    bottom: usize,
    top: usize,
}

impl UserStackLayout {
    fn new(top: usize, size: usize) -> Result<Self, error::Error> {
        let page = PageEntry::PAGE_SIZE;
        if size == 0
            || !size.is_multiple_of(page)
            || !top.is_multiple_of(page)
            // `top` is exclusive, so it may sit on the window's upper bound;
            // anything past it is a VA this format cannot map.
            || top > (1usize << <PageEntry as PageFormat>::VA_WINDOW_BITS)
        {
            return Err(error::code::EINVAL);
        }
        let bottom = top.checked_sub(size).ok_or(error::code::EINVAL)?;
        let guard_start = bottom.checked_sub(page).ok_or(error::code::EINVAL)?;
        Ok(Self {
            guard_start,
            bottom,
            top,
        })
    }
    pub fn guard_start(&self) -> usize {
        self.guard_start
    }
    pub fn bottom(&self) -> usize {
        self.bottom
    }
    pub fn top(&self) -> usize {
        self.top
    }
    pub fn size(&self) -> usize {
        self.top - self.bottom
    }
    pub fn initial_sp(&self) -> usize {
        self.top
    }
}

impl<F: FrameAllocator> AddressSpaceState<F> {
    /// Validate every destination page before a write. The caller holds the
    /// state lock across this check and the copy, so mappings cannot disappear.
    pub(super) fn validate_stack_write(
        &self,
        destination: usize,
        len: usize,
    ) -> Result<(), error::Error> {
        let layout = self.user_stack.ok_or(error::code::ENOENT)?;
        let end = destination.checked_add(len).ok_or(error::code::EINVAL)?;
        if destination < layout.bottom() || end > layout.top() {
            return Err(error::code::EINVAL);
        }
        let vma = self.vmas.get(&layout.bottom()).ok_or(error::code::EIO)?;
        if vma.end() != layout.top()
            || !vma
                .flags()
                .contains(MemFlags::READ | MemFlags::WRITE | MemFlags::USER)
        {
            return Err(error::code::EIO);
        }
        let mut cursor = destination;
        while cursor < end {
            self.mapper.translate(cursor).ok_or(error::code::EIO)?;
            cursor += (PageEntry::PAGE_SIZE - cursor % PageEntry::PAGE_SIZE).min(end - cursor);
        }
        Ok(())
    }

    pub(super) fn write_user_stack(
        &mut self,
        destination: usize,
        bytes: &[u8],
    ) -> Result<(), error::Error> {
        self.validate_stack_write(destination, bytes.len())?;
        let mut copied = 0;
        while copied < bytes.len() {
            let va = destination + copied;
            let len = (PageEntry::PAGE_SIZE - va % PageEntry::PAGE_SIZE).min(bytes.len() - copied);
            let physical = self.mapper.translate(va).expect("validated stack page");
            let target = kernel_phys_to_virt(physical).into_raw() as *mut u8;
            // SAFETY: validation restricts the complete destination to live,
            // exclusively owned stack backing. The state lock excludes other
            // walkers/writers; no user thread can access this inactive space.
            // The source slice is kernel memory and both chunks are in bounds.
            unsafe { core::ptr::copy(bytes.as_ptr().add(copied), target, len) };
            copied += len;
        }
        Ok(())
    }

    pub(super) fn manages_vma(&self, start: usize) -> bool {
        self.user_stack
            .is_some_and(|layout| start == layout.guard_start() || start == layout.bottom())
    }

    pub(super) fn new(allocator: F) -> Result<Self, error::Error> {
        // SAFETY: FrameAllocator guarantees disjoint, direct-map-writable
        // frames. PageEntry is configured for this kernel. Tables stay inactive.
        let mapper = unsafe { PageMapper::create(allocator) }.map_err(|_| error::code::ENOMEM)?;
        Ok(Self {
            vmas: BTreeMap::new(),
            mapper,
            user_stack: None,
        })
    }

    pub(super) fn init_user_stack(
        &mut self,
        top: usize,
        size: usize,
    ) -> Result<UserStackLayout, error::Error> {
        if self.user_stack.is_some() {
            return Err(error::code::EEXIST);
        }
        let layout = UserStackLayout::new(top, size)?;
        if AddressSpace::overlaps(&self.vmas, layout.guard_start(), layout.top()) {
            return Err(error::code::EEXIST);
        }
        let flags = MemFlags::READ | MemFlags::WRITE | MemFlags::USER;
        let guard = Vma::new(layout.guard_start(), layout.bottom(), MemFlags::empty())?;
        let stack = Vma::new(layout.bottom(), layout.top(), flags)?;
        self.vmas.insert(guard.start(), guard);
        self.vmas.insert(stack.start(), stack);
        // SAFETY: the caller serializes the whole state; this range was
        // exclusively reserved, has no users, and this table was never active.
        let mapped = unsafe {
            self.mapper.map_owned_range(
                VirtualAddress::new(layout.bottom()),
                layout.size(),
                MemAttribute {
                    flags,
                    memory_type: MemType::Normal(CachePolicy::WriteBack),
                },
                FrameInit::Zeroed,
                || {},
            )
        };
        if mapped.is_err() {
            self.vmas.remove(&guard.start());
            self.vmas.remove(&stack.start());
            return Err(error::code::ENOMEM);
        }
        self.user_stack = Some(layout);
        Ok(layout)
    }
}

impl<F: FrameAllocator> AddressSpaceState<F> {
    /// Find the lowest `align`-aligned, `len`-sized free hole in
    /// `[floor, ceil)`. `len` and `align` must be nonzero page multiples.
    /// Returns the hole start, or `None` if no such hole fits.
    pub(super) fn find_free_range(
        &self,
        floor: usize,
        ceil: usize,
        len: usize,
        align: usize,
    ) -> Option<usize> {
        if len == 0 || align == 0 || !align.is_power_of_two() {
            return None;
        }
        let mut cursor = floor.checked_add(align - 1)? & !(align - 1);
        let limit = ceil.checked_sub(len)?;
        while cursor <= limit {
            let end = cursor.checked_add(len)?;
            // VMAs are non-overlapping and keyed by start. The rightmost VMA
            // starting below `end` is the only candidate that can cover
            // `cursor`: any earlier VMA ends before it starts, and any later
            // VMA starts at or after `end`. Inspecting a predecessor that
            // begins before `cursor` is what lets one step jump over a mapped
            // range instead of retrying the same placement from the floor.
            match self.vmas.range(..end).next_back() {
                Some((_, vma)) if vma.end() > cursor => {
                    cursor = vma.end().checked_add(align - 1)? & !(align - 1);
                }
                _ => return Some(cursor),
            }
        }
        None
    }

    /// Back an exclusively reserved `[start, start+len)` image range with
    /// zeroed, user read/write frames and register its VMA. The table stays
    /// inactive. On failure no VMA or mapping is left behind.
    pub(super) fn load_image_range(
        &mut self,
        start: usize,
        len: usize,
        flags: MemFlags,
    ) -> Result<(), error::Error> {
        let end = start.checked_add(len).ok_or(error::code::EINVAL)?;
        if AddressSpace::overlaps(&self.vmas, start, end) {
            return Err(error::code::EEXIST);
        }
        let vma = Vma::new(start, end, flags)?;
        self.vmas.insert(start, vma);
        // SAFETY: the caller serialized this state, the range was just reserved
        // exclusively, has no users, and this table was never active.
        let mapped = unsafe {
            self.mapper.map_owned_range(
                VirtualAddress::new(start),
                len,
                MemAttribute {
                    flags,
                    memory_type: MemType::Normal(CachePolicy::WriteBack),
                },
                FrameInit::Zeroed,
                || {},
            )
        };
        if mapped.is_err() {
            self.vmas.remove(&start);
            return Err(error::code::ENOMEM);
        }
        Ok(())
    }

    /// Release a loaded image range: retire its mappings and drop every VMA
    /// fragment covering the range.
    ///
    /// `protect_image` splits the loader's single allocation VMA into
    /// per-segment fragments, so removing only the VMA keyed at `start` would
    /// leave the tail fragments behind in the tree.
    pub(super) fn release_image(&mut self, start: usize, len: usize) {
        let end = start.saturating_add(len);
        let keys: Vec<usize> = self
            .vmas
            .range(..end)
            .filter(|(_, vma)| vma.end() > start)
            .map(|(&key, _)| key)
            .collect();
        for key in keys {
            self.vmas.remove(&key);
        }
        // SAFETY: the caller exclusively owns this range and serializes the
        // state; tables have never been active.
        unsafe {
            self.mapper
                .release_owned_range(VirtualAddress::new(start), len, || {});
        }
    }

    /// Snapshot the VMAs covering `[start, end)` as `(start, end, flags)`
    /// pieces. Fails with `EIO` unless the range is fully covered, so
    /// `protect_image` never narrows bytes that no VMA owns.
    fn covering_image_vmas(
        &self,
        start: usize,
        end: usize,
    ) -> Result<Vec<(usize, usize, MemFlags)>, error::Error> {
        let mut pieces = Vec::new();
        let mut covered = start;
        for (&key, vma) in self.vmas.range(..end) {
            if vma.end() <= start {
                continue;
            }
            if key > covered {
                return Err(error::code::EIO);
            }
            covered = covered.max(vma.end());
            pieces.push((key, vma.end(), vma.flags()));
        }
        if covered < end {
            return Err(error::code::EIO);
        }
        Ok(pieces)
    }

    /// Replace the VMA coverage of `[start, end)` with `flags`, keeping the
    /// old flags before `start` and after `end` as separate fragments. The
    /// caller has already checked the range is fully covered by `pieces`.
    fn set_image_vma_flags(
        &mut self,
        start: usize,
        end: usize,
        flags: MemFlags,
        pieces: Vec<(usize, usize, MemFlags)>,
    ) -> Result<(), error::Error> {
        for &(key, _, _) in &pieces {
            self.vmas.remove(&key);
        }
        // Coalesce consecutive fragments that end up with the same flags
        // (for example a whole-range NONE reprotect over an already split
        // image yields one VMA again). Merging stays inside the rebuilt span;
        // VMAs outside `[start, end)` are never joined.
        let mut fragments: Vec<(usize, usize, MemFlags)> = Vec::new();
        for (vma_start, vma_end, old_flags) in pieces {
            let mid_start = vma_start.max(start);
            let mid_end = vma_end.min(end);
            for (fragment_start, fragment_end, fragment_flags) in [
                (vma_start, mid_start, old_flags),
                (mid_start, mid_end, flags),
                (mid_end, vma_end, old_flags),
            ] {
                if fragment_start >= fragment_end {
                    continue;
                }
                match fragments.last_mut() {
                    Some(last) if last.1 == fragment_start && last.2 == fragment_flags => {
                        last.1 = fragment_end;
                    }
                    _ => fragments.push((fragment_start, fragment_end, fragment_flags)),
                }
            }
        }
        for (fragment_start, fragment_end, fragment_flags) in fragments {
            let vma = Vma::new(fragment_start, fragment_end, fragment_flags)?;
            self.vmas.insert(fragment_start, vma);
        }
        Ok(())
    }

    /// Rewrite the access attributes of a loaded image range in place.
    /// `flags` with no READ/WRITE/EXECUTE revokes access (NONE) while retaining
    /// backing; otherwise the range becomes accessible with `flags`.
    ///
    /// Both layers of the permission model are updated: the page-table leaves
    /// and the VMA tree. The loader allocates the image as one READ|WRITE|USER
    /// VMA and then narrows it per segment; mirroring those `flags` into the
    /// VMA (splitting it at `[start, end)`) keeps the two in agreement. Fault
    /// handlers consult the VMA flags — without this, a store to an RX text
    /// page passes the "is the VMA writable?" check in the COW path and is
    /// silently repaired as a writable private copy, defeating W^X.
    pub(super) fn protect_image(
        &mut self,
        start: usize,
        len: usize,
        flags: MemFlags,
    ) -> Result<(), error::Error> {
        if len == 0 {
            return Ok(());
        }
        let end = start.checked_add(len).ok_or(error::code::EINVAL)?;
        // Permissions are a property of whole pages: `reprotect_range` rewrites
        // every page the byte range touches, and a segment's `p_memsz` is not
        // page-aligned. Round the VMA split to the same page span so the VMA
        // boundaries stay page-aligned (fork duplicates whole pages and rejects
        // byte-granular VMAs) and agree with the leaf that was rewritten.
        let page_start = start & !(PageEntry::PAGE_SIZE - 1);
        let page_end = end
            .checked_add(PageEntry::PAGE_SIZE - 1)
            .ok_or(error::code::EINVAL)?
            & !(PageEntry::PAGE_SIZE - 1);
        // Snapshot the covering VMAs first so an uncovered range leaves both
        // the page table and the VMA tree untouched.
        let pieces = self.covering_image_vmas(page_start, page_end)?;
        // SAFETY: the caller serializes this state and exclusively owns the
        // range; the table is inactive.
        unsafe {
            self.mapper.reprotect_range(
                VirtualAddress::new(start),
                len,
                MemAttribute {
                    flags,
                    memory_type: MemType::Normal(CachePolicy::WriteBack),
                },
                || {},
            )
        }
        .map_err(|e| {
            log::warn!("reprotect_range({:#x}, {}, {:?}): {}", start, len, flags, e);
            error::code::EIO
        })?;
        self.set_image_vma_flags(page_start, page_end, flags, pieces)
    }

    /// Read bytes from a loaded image range into a kernel buffer, checking the
    /// source VMA and every backing page before reading. Mirrors `write_image`.
    /// The page table is the live permission authority: a `translate` succeeds
    /// only while a leaf is valid, so a NONE-revoked range correctly rejects
    /// reads even though the backing PFN is retained.
    pub(super) fn read_image(&self, source: usize, bytes: &mut [u8]) -> Result<(), error::Error> {
        self.validate_image_read(source, bytes.len())?;
        let mut copied = 0;
        while copied < bytes.len() {
            let va = source + copied;
            let len = (PageEntry::PAGE_SIZE - va % PageEntry::PAGE_SIZE).min(bytes.len() - copied);
            let physical = self.mapper.translate(va).expect("validated image page");
            let src = kernel_phys_to_virt(physical).into_raw() as *const u8;
            // SAFETY: validation restricts the complete source to live, valid
            // image backing. The state lock excludes other walkers; no user
            // thread can access this inactive space. Both slices are in bounds.
            unsafe { core::ptr::copy(src, bytes.as_mut_ptr().add(copied), len) };
            copied += len;
        }
        Ok(())
    }

    /// Copy kernel bytes into a loaded image range, checking the destination
    /// VMA and every backing page before writing. Mirrors `write_user_stack`.
    pub(super) fn write_image(
        &mut self,
        destination: usize,
        bytes: &[u8],
    ) -> Result<(), error::Error> {
        self.validate_image_write(destination, bytes.len())?;
        let mut copied = 0;
        while copied < bytes.len() {
            let va = destination + copied;
            let len = (PageEntry::PAGE_SIZE - va % PageEntry::PAGE_SIZE).min(bytes.len() - copied);
            let physical = self.mapper.translate(va).expect("validated image page");
            let target = kernel_phys_to_virt(physical).into_raw() as *mut u8;
            // SAFETY: validation restricts the complete destination to live,
            // exclusively owned image backing. The state lock excludes other
            // walkers/writers; no user thread can access this inactive space.
            // The source slice is kernel memory and both chunks are in bounds.
            unsafe { core::ptr::copy(bytes.as_ptr().add(copied), target, len) };
            copied += len;
        }
        Ok(())
    }

    /// Zero `len` bytes of a loaded image range starting at `destination`.
    pub(super) fn zero_image(
        &mut self,
        destination: usize,
        len: usize,
    ) -> Result<(), error::Error> {
        self.validate_image_write(destination, len)?;
        let mut zeroed = 0;
        while zeroed < len {
            let va = destination + zeroed;
            let chunk = (PageEntry::PAGE_SIZE - va % PageEntry::PAGE_SIZE).min(len - zeroed);
            let physical = self.mapper.translate(va).expect("validated image page");
            let target = kernel_phys_to_virt(physical).into_raw() as *mut u8;
            // SAFETY: same exclusivity and validation as write_image.
            unsafe { core::ptr::write_bytes(target, 0, chunk) };
            zeroed += chunk;
        }
        Ok(())
    }

    /// Validate every destination page before an image write. The caller holds
    /// the state lock across this check and the copy, so mappings cannot vanish.
    fn validate_image_write(&self, destination: usize, len: usize) -> Result<(), error::Error> {
        self.validate_image_span(
            destination,
            len,
            MemFlags::READ | MemFlags::WRITE | MemFlags::USER,
        )
    }

    /// Validate every source page before an image read. The caller holds the
    /// state lock across this check and the copy, so mappings cannot vanish.
    fn validate_image_read(&self, source: usize, len: usize) -> Result<(), error::Error> {
        self.validate_image_span(source, len, MemFlags::READ | MemFlags::USER)
    }

    /// Check `[addr, addr + len)` against both layers of the permission model:
    /// every covering VMA must grant every bit in `required`, and every page
    /// must be a live leaf (`translate` succeeds — a NONE-revoked page keeps
    /// its bare PFN but fails here). The range may span several VMA fragments
    /// produced by `protect_image`.
    fn validate_image_span(
        &self,
        addr: usize,
        len: usize,
        required: MemFlags,
    ) -> Result<(), error::Error> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len).ok_or(error::code::EINVAL)?;
        let mut cursor = addr;
        while cursor < end {
            let (_, vma) = self
                .vmas
                .range(..=cursor)
                .next_back()
                .filter(|(_, vma)| vma.contains(cursor))
                .ok_or(error::code::EIO)?;
            if !vma.flags().contains(required) {
                return Err(error::code::EIO);
            }
            let segment_end = vma.end().min(end);
            let mut page = cursor;
            while page < segment_end {
                self.mapper.translate(page).ok_or(error::code::EIO)?;
                page +=
                    (PageEntry::PAGE_SIZE - page % PageEntry::PAGE_SIZE).min(segment_end - page);
            }
            cursor = segment_end;
        }
        Ok(())
    }
}

impl<F: FrameAllocator> Drop for AddressSpaceState<F> {
    fn drop(&mut self) {
        if let Some(layout) = self.user_stack.take() {
            // SAFETY: state destruction has exclusive access, the recorded
            // interval owns all its backing, and tables have never been active.
            unsafe {
                self.mapper.release_owned_range(
                    VirtualAddress::new(layout.bottom()),
                    layout.size(),
                    || {},
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::{
        kernel_phys_to_virt,
        paging::first_fit::{tests::Fixture, FrameState},
    };
    use alloc::sync::Arc;
    use blueos_test_macro::test;
    const P: usize = 4096;
    const TOP: usize = 0x40000;

    #[test]
    fn user_stack_is_zeroed_guarded_and_owned() {
        let fixture = Fixture::new([FrameState::Free; 16]);
        let allocator = fixture.frame_allocator();
        let seed = allocator.alloc_owned_frames(16).unwrap();
        let ptr = kernel_phys_to_virt(seed.address()).into_raw() as *mut u8;
        // SAFETY: this guard exclusively owns all fixture backing, before mapping.
        unsafe { ptr.write_bytes(0xa5, 16 * P) };
        drop(seed);
        let mut state = AddressSpaceState::new(allocator).unwrap();
        assert!(state.user_stack.is_none());
        let layout = state.init_user_stack(TOP, 2 * P).unwrap();
        assert_eq!(
            (layout.guard_start(), layout.bottom(), layout.top()),
            (0x3d000, 0x3e000, 0x40000)
        );
        assert_eq!((layout.size(), layout.initial_sp()), (8192, 0x40000));
        assert_eq!(layout.initial_sp() % 16, 0);
        assert_eq!(state.vmas.len(), 2);
        assert_eq!(state.vmas[&0x3d000].flags(), MemFlags::empty());
        assert_eq!(
            state.vmas[&0x3e000].flags(),
            MemFlags::READ | MemFlags::WRITE | MemFlags::USER
        );
        assert!(state.mapper.translate(0x3d000).is_none());
        assert!(state.mapper.translate(0x3cfff).is_none());
        assert!(state.mapper.translate(0x40000).is_none());
        let first = state.mapper.translate(0x3e000).unwrap();
        assert_ne!(Some(first), state.mapper.translate(0x3f000));
        for va in [0x3e000, 0x3f000] {
            let physical = state.mapper.translate(va).unwrap();
            let ptr = kernel_phys_to_virt(physical).into_raw() as *const u8;
            // SAFETY: the inactive state owns these live mapped frames.
            assert!(unsafe { core::slice::from_raw_parts(ptr, P) }
                .iter()
                .all(|byte| *byte == 0));
            // Descriptor bit layout is AArch64's; Sv39 encodes permissions in
            // the low flag bits instead (covered by the pa.rs page tests).
            #[cfg(target_arch = "aarch64")]
            {
                let entry = state.mapper.leaf_descriptor(va).unwrap();
                assert_eq!((entry >> 6) & 3, 1); // user read/write
                assert_ne!(entry & (1 << 11), 0); // non-global
                assert_ne!(entry & (1usize << 53), 0); // PXN
                assert_ne!(entry & (1usize << 54), 0); // UXN
            }
        }
        assert_eq!(
            allocator.frame_stats().unwrap().allocated,
            PageEntry::LEVELS as usize + 2
        );
        drop(state);
        assert_eq!(allocator.frame_stats().unwrap().free, 16);
    }

    #[test]
    fn user_stack_rejects_invalid_layout_without_allocating() {
        let fixture = Fixture::new([FrameState::Free; 16]);
        let allocator = fixture.frame_allocator();
        let mut state = AddressSpaceState::new(allocator).unwrap();
        let before = allocator.frame_stats().unwrap();
        for size in [0, 1, P + 1, TOP, TOP + P, usize::MAX] {
            assert_eq!(state.init_user_stack(TOP, size), Err(error::code::EINVAL));
            assert!(state.vmas.is_empty());
            assert!(state.user_stack.is_none());
            assert_eq!(allocator.frame_stats().unwrap(), before);
        }
    }

    #[test]
    fn user_stack_partial_oom_rolls_back_and_allows_retry() {
        // Two backing pages plus LEVELS-1 child tables are needed beyond the root.
        let required = PageEntry::LEVELS as usize + 1;
        for budget in 0..required {
            let fixture = Fixture::new([FrameState::Free; 16]);
            let allocator = fixture.frame_allocator();
            let mut state = AddressSpaceState::new(allocator).unwrap();
            let original = Vma::new(0x1000, 0x2000, MemFlags::READ).unwrap();
            state.vmas.insert(original.start(), original);
            let held = allocator.alloc_owned_frames(15 - budget).unwrap();
            let before = allocator.frame_stats().unwrap();
            assert_eq!(state.init_user_stack(TOP, 2 * P), Err(error::code::ENOMEM));
            let after = allocator.frame_stats().unwrap();
            assert_eq!(
                (after.free, after.allocated),
                (before.free, before.allocated)
            );
            assert_eq!(state.vmas.len(), 1);
            assert_eq!(state.vmas[&0x1000], original);
            assert!(state.user_stack.is_none());
            assert!(state.mapper.translate(0x3e000).is_none());
            assert!(state.mapper.translate(0x3f000).is_none());
            drop(held);
            state.init_user_stack(TOP, 2 * P).unwrap();
            drop(state);
            assert_eq!(allocator.frame_stats().unwrap().free, 16);
        }
    }

    #[test]
    fn user_stack_drop_preserves_unrelated_leaf_backing() {
        let fixture = Fixture::new([FrameState::Free; 16]);
        let allocator = fixture.frame_allocator();
        let unrelated = allocator.alloc_zeroed_frame().unwrap();
        let mut state = AddressSpaceState::new(allocator).unwrap();
        state
            .mapper
            .map_range(
                VirtualAddress::new(0x2000),
                unrelated.address(),
                P,
                MemAttribute {
                    flags: MemFlags::READ | MemFlags::WRITE | MemFlags::USER,
                    memory_type: MemType::Normal(CachePolicy::WriteBack),
                },
            )
            .unwrap();
        state
            .vmas
            .insert(0x2000, Vma::new(0x2000, 0x3000, MemFlags::READ).unwrap());
        state.init_user_stack(TOP, 2 * P).unwrap();
        drop(state);
        assert_eq!(allocator.frame_stats().unwrap().free, 15);
        drop(unrelated);
        assert_eq!(allocator.frame_stats().unwrap().free, 16);
    }
    #[test]
    fn user_stack_public_layout_leaves_cpu_tables_unchanged() {
        // TTBR0/TTBR1 are AArch64 system registers. RV64 paging uses `satp`
        // and has no equivalent pair; the layout assertions below are the part
        // of this test that is arch-neutral.
        #[cfg(target_arch = "aarch64")]
        use aarch64_cpu::registers::{TTBR0_EL1, TTBR1_EL1};
        #[cfg(target_arch = "aarch64")]
        use tock_registers::interfaces::Readable;
        #[cfg(target_arch = "aarch64")]
        let before = (TTBR0_EL1.get(), TTBR1_EL1.get());
        let space = AddressSpace::new().unwrap();
        assert!(space.user_stack().is_none());
        let end = space.user_end();
        let layout = space.init_user_stack(2 * P).unwrap();
        assert_eq!(layout.top(), end);
        assert_eq!(layout.bottom(), end - 8192);
        assert_eq!(layout.guard_start(), end - 12288);
        assert_eq!(layout.initial_sp(), end);
        assert_eq!(layout.initial_sp() % 16, 0);
        assert_eq!(space.user_stack(), Some(layout));
        assert_eq!(space.init_user_stack(P), Err(error::code::EEXIST));
        assert_eq!(space.user_stack(), Some(layout));
        #[cfg(target_arch = "aarch64")]
        assert_eq!((TTBR0_EL1.get(), TTBR1_EL1.get()), before);
    }

    #[test]
    fn user_stack_rejects_guard_stack_and_crossing_conflicts() {
        for offsets in [(3 * P, 2 * P), (2 * P, P), (2 * P + 1, 2 * P - 1)] {
            let space = AddressSpace::new().unwrap();
            let top = space.user_end();
            let original = space
                .reserve(top - offsets.0, top - offsets.1, MemFlags::READ)
                .unwrap();
            assert_eq!(space.init_user_stack(2 * P), Err(error::code::EEXIST));
            assert!(space.user_stack().is_none());
            assert_eq!(space.count(), 1);
            assert_eq!(space.find_containing(original.start()), Some(original));
        }
    }

    #[test]
    fn user_stack_managed_vmas_reject_metadata_mutation() {
        let space = AddressSpace::new().unwrap();
        let layout = space.init_user_stack(2 * P).unwrap();
        for start in [layout.guard_start(), layout.bottom()] {
            let original = space.find_containing(start).unwrap();
            assert!(space.remove(start).is_none());
            assert_eq!(
                space.extend_up(start, original.end()),
                Err(error::code::EBUSY)
            );
            assert_eq!(space.split_at(start, start + 1), Err(error::code::EBUSY));
            assert_eq!(space.merge_with_next(start), Err(error::code::EBUSY));
            assert_eq!(space.find_containing(start), Some(original));
            assert_eq!(
                space.reserve(start, start + 1, MemFlags::READ),
                Err(error::code::EEXIST)
            );
            assert_eq!(
                space.insert(Vma::new(start, start + 1, MemFlags::READ).unwrap()),
                Err(error::code::EEXIST)
            );
        }
        let neighbor = space
            .reserve(
                layout.guard_start() - P,
                layout.guard_start(),
                MemFlags::empty(),
            )
            .unwrap();
        assert_eq!(
            space.merge_with_next(neighbor.start()),
            Err(error::code::EBUSY)
        );
        assert_eq!(
            space.extend_up(neighbor.start(), layout.guard_start() + 1),
            Err(error::code::EINVAL)
        );
        assert_eq!(space.find_containing(neighbor.start()), Some(neighbor));
        assert_eq!(space.count(), 3);
        assert_eq!(space.extend_up(usize::MAX, 0), Err(error::code::ENOENT));
        assert_eq!(space.split_at(usize::MAX, 0), Err(error::code::ENOENT));
        assert_eq!(space.merge_with_next(usize::MAX), Err(error::code::ENOENT));
    }

    #[test]
    fn user_stack_concurrent_initialization_has_one_winner() {
        use crate::sync::{ConstBarrier, SpinLock};
        let space = Arc::new(AddressSpace::new().unwrap());
        let barrier = Arc::new(ConstBarrier::<2>::new());
        let result = Arc::new(SpinLock::new(None));
        let other_space = space.clone();
        let other_barrier = barrier.clone();
        let other_result = result.clone();
        let _worker = crate::thread::spawn(move || {
            other_barrier.wait();
            *other_result.irqsave_lock() = Some(other_space.init_user_stack(2 * P));
        })
        .unwrap();
        barrier.wait();
        let local = space.init_user_stack(2 * P);
        let deadline = crate::time::Tick::after(crate::time::Tick::from_millis(5000));
        let remote = loop {
            if let Some(value) = *result.irqsave_lock() {
                break value;
            }
            assert!(
                !deadline.is_elapsed(),
                "stack initialization worker timed out"
            );
            crate::scheduler::yield_me();
        };
        let winner = match (local, remote) {
            (Ok(layout), Err(err)) | (Err(err), Ok(layout)) => {
                assert_eq!(err, error::code::EEXIST);
                layout
            }
            pair => panic!("expected exactly one initialized stack: {:?}", pair),
        };
        assert_eq!(space.user_stack(), Some(winner));
        assert_eq!(space.count(), 2);
    }

    #[test]
    fn find_free_range_skips_predecessor_covering_floor() {
        let fixture = Fixture::new([FrameState::Free; 16]);
        let allocator = fixture.frame_allocator();
        let mut state = AddressSpaceState::new(allocator).unwrap();
        state
            .vmas
            .insert(P, Vma::new(P, 4 * P, MemFlags::READ).unwrap());
        // The VMA starts below the aligned floor `2P`; its predecessor check
        // must skip the whole mapping in one step instead of returning it.
        assert_eq!(state.find_free_range(2 * P, 16 * P, 2 * P, P), Some(4 * P));
        assert_eq!(state.find_free_range(0, 16 * P, P, P), Some(0));
        assert_eq!(state.find_free_range(0, 16 * P, 2 * P, 2 * P), Some(4 * P));
        assert_eq!(state.find_free_range(P, 3 * P, P, P), None);
    }

    #[test]
    fn protect_image_mirrors_permissions_into_split_vmas() {
        let fixture = Fixture::new([FrameState::Free; 16]);
        let allocator = fixture.frame_allocator();
        let mut state = AddressSpaceState::new(allocator).unwrap();
        let base = 0x10000;
        let rw = MemFlags::READ | MemFlags::WRITE | MemFlags::USER;
        let rx = MemFlags::READ | MemFlags::EXECUTE | MemFlags::USER;
        state.load_image_range(base, 4 * P, rw).unwrap();
        assert_eq!(state.vmas.len(), 1);

        // Narrow the middle two pages to RX, as the loader does per segment.
        // The byte range is deliberately not page-aligned (a segment's
        // `p_memsz` is not): the split must round to whole pages.
        state
            .protect_image(base + P + 0x100, 2 * P - 0x200, rx)
            .unwrap();
        assert_eq!(state.vmas.len(), 3);
        assert_eq!(state.vmas[&base].flags(), rw);
        assert_eq!(state.vmas[&base].end(), base + P);
        assert_eq!(state.vmas[&(base + P)].flags(), rx);
        assert_eq!(state.vmas[&(base + P)].end(), base + 3 * P);
        assert_eq!(state.vmas[&(base + 3 * P)].flags(), rw);
        assert_eq!(state.vmas[&(base + 3 * P)].end(), base + 4 * P);

        // The VMA now agrees with the leaves: kernel-side writes into the RX
        // segment are refused (and a user store fault is not COW-repaired).
        assert_eq!(state.write_image(base + P, &[0x11]), Err(error::code::EIO));
        assert_eq!(state.zero_image(base + P, P), Err(error::code::EIO));
        let mut byte = [0u8; 1];
        assert!(state.read_image(base + P, &mut byte).is_ok());
        // The untouched RW fragments still accept writes.
        assert!(state.write_image(base, &[0x5a]).is_ok());
        assert!(state.write_image(base + 3 * P, &[0xa5]).is_ok());

        // Whole-range NONE keeps one VMA spanning the allocation; restoring
        // RX re-splits it without losing coverage.
        state.protect_image(base, 4 * P, MemFlags::USER).unwrap();
        assert_eq!(state.vmas.len(), 1);
        assert_eq!(state.vmas[&base].flags(), MemFlags::USER);
        assert!(state.write_image(base, &[1]).is_err());
        state.protect_image(base + P, 2 * P, rx).unwrap();
        assert_eq!(state.vmas.len(), 3);

        // Releasing the image removes every fragment, not only the head, and
        // returns every frame (including the NONE-revoked outer pages).
        state.release_image(base, 4 * P);
        assert!(state.vmas.is_empty());
        drop(state);
        assert_eq!(allocator.frame_stats().unwrap().free, 16);
    }
}
