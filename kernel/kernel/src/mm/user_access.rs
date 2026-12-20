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

//! Byte transfers between kernel buffers and a user address space.
//!
//! RV64 runs the kernel in M-mode with no `satp` of its own, so the kernel's
//! own loads and stores never resolve a user virtual address. Every transfer
//! therefore walks the user range one page at a time: translate the VA through
//! the process root table, then reach the frame through the kernel direct-map
//! alias.
//!
//! A transfer is all-or-nothing: an unmapped page, a leaf without the `U` bit,
//! or one missing the permission the direction needs fails with `EFAULT`
//! before the caller's data is returned. Pages that `fork` write-protected for
//! copy-on-write carry no `W` leaf; a kernel store into such a page of the
//! current process first drives the same COW resolution the user-store fault
//! handler uses, so syscalls that fill user buffers keep working after fork.

use crate::{
    arch::page::PageEntry,
    error,
    mm::{kernel_phys_to_virt, paging::mapper::translate_root, MemFlags},
};
use core::cmp;

/// Chunking granularity of the user walk. A larger leaf still translates; the
/// walk only has to stop at page boundaries so each chunk has one permission
/// set.
const PAGE_SIZE: usize = 4096;

/// Root table of the calling thread's process.
///
/// # Errors
/// - [`error::code::EINVAL`] — the calling thread has no process, which means
///   the caller is not a user-mode syscall and has no user space to name.
pub fn current_root() -> Result<usize, error::Error> {
    let thread = crate::scheduler::current_thread_ref();
    let process = thread.process().ok_or(error::code::EINVAL)?;
    Ok(process.address_space().root_address().into_raw())
}

/// Copy `dst.len()` bytes from user address `src` into `dst`.
///
/// # Errors
/// - [`error::code::EFAULT`] — the range is unmapped or not user-readable.
pub fn copy_from_user(root: usize, dst: &mut [u8], src: usize) -> Result<(), error::Error> {
    let mut filled = 0;
    for_each_user_chunk(root, src, dst.len(), false, |kaddr, chunk| {
        // SAFETY: the leaf covering `kaddr` is user-readable, so the frame is
        // mapped and readable through the direct map; `filled + chunk` stays
        // inside `dst` because the walk never covers more than `dst.len()`.
        unsafe {
            core::ptr::copy_nonoverlapping(kaddr as *const u8, dst.as_mut_ptr().add(filled), chunk);
        }
        filled += chunk;
    })
}

/// Copy `src` into user address `dst`.
///
/// # Errors
/// - [`error::code::EFAULT`] — the range is unmapped or not user-writable.
pub fn copy_to_user(root: usize, dst: usize, src: &[u8]) -> Result<(), error::Error> {
    let mut copied = 0;
    for_each_user_chunk(root, dst, src.len(), true, |kaddr, chunk| {
        // SAFETY: the leaf covering `kaddr` is user-writable, so the frame is
        // mapped and writable through the direct map; `copied + chunk` stays
        // inside `src`.
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr().add(copied), kaddr as *mut u8, chunk);
        }
        copied += chunk;
    })
}

/// Copy a NUL-terminated user string into `dst`, returning its length without
/// the terminator.
///
/// # Errors
/// - [`error::code::EFAULT`] — the string leaves user-readable memory before
///   it terminates.
/// - [`error::code::ENAMETOOLONG`] — no terminator fits in `dst`.
pub fn copy_string_from_user(
    root: usize,
    dst: &mut [u8],
    src: usize,
) -> Result<usize, error::Error> {
    let mut done = 0;
    while done < dst.len() {
        let current = src.checked_add(done).ok_or(error::code::EFAULT)?;
        let offset_in_page = current & (PAGE_SIZE - 1);
        let chunk = cmp::min(PAGE_SIZE - offset_in_page, dst.len() - done);
        // Translate once per page instead of once per byte: path strings are
        // the hottest user-memory inputs to openat/execve.
        let (phys, flags) =
            translate_root::<PageEntry>(root, current).ok_or(error::code::EFAULT)?;
        if !flags.contains(MemFlags::READ | MemFlags::USER) {
            return Err(error::code::EFAULT);
        }
        let kaddr = kernel_phys_to_virt(phys).into_raw() as *const u8;
        // SAFETY: the leaf is user-readable, so the direct map covers this whole
        // page chunk; clamping to the page boundary keeps every byte mapped.
        let bytes = unsafe { core::slice::from_raw_parts(kaddr, chunk) };
        if let Some(terminator) = bytes.iter().position(|&byte| byte == 0) {
            dst[done..done + terminator].copy_from_slice(&bytes[..terminator]);
            return Ok(done + terminator);
        }
        dst[done..done + chunk].copy_from_slice(bytes);
        done += chunk;
    }
    Err(error::code::ENAMETOOLONG)
}

/// Split `[va, va + len)` at page boundaries and hand each mapped chunk to
/// `consume` as a direct-map address.
///
/// `write` picks the permission set the leaf has to carry: `READ | WRITE |
/// USER` for a store, `READ | USER` for a load.
fn for_each_user_chunk(
    root: usize,
    va: usize,
    len: usize,
    write: bool,
    mut consume: impl FnMut(usize, usize),
) -> Result<(), error::Error> {
    let required = if write {
        MemFlags::READ | MemFlags::WRITE | MemFlags::USER
    } else {
        MemFlags::READ | MemFlags::USER
    };
    let mut done = 0;
    while done < len {
        let current = va.checked_add(done).ok_or(error::code::EFAULT)?;
        let offset_in_page = current & (PAGE_SIZE - 1);
        let chunk = cmp::min(PAGE_SIZE - offset_in_page, len - done);
        let mut translated = translate_root::<PageEntry>(root, current);
        if write && translated.is_none() && resolve_demand_page(root, current) {
            translated = translate_root::<PageEntry>(root, current);
        }
        if write
            && let Some((_, flags)) = translated
            && !flags.contains(MemFlags::WRITE)
        {
            // A page that `fork` left with the COW-cleared W bit is still a
            // legitimate destination for a kernel copy once it is resolved;
            // the user-store fault handler never sees this store.
            resolve_cow_page(root, current);
            translated = translate_root::<PageEntry>(root, current);
        }
        let (phys, flags) = translated.ok_or(error::code::EFAULT)?;
        if !flags.contains(required) {
            return Err(error::code::EFAULT);
        }
        let kaddr = kernel_phys_to_virt(phys).into_raw();
        consume(kaddr, chunk);
        done += chunk;
    }
    Ok(())
}

/// Resolve a fork-protected page of the calling process before writing into
/// it from the kernel. `try_handle_user_store_fault` acts on the active user
/// root, so it is only invoked when that root is the space being copied to.
fn resolve_cow_page(root: usize, va: usize) {
    let Ok(current) = current_root() else {
        return;
    };
    if current != root {
        return;
    }
    let _ = crate::mm::cow::try_handle_user_store_fault(va);
}

/// Fault in an anonymous or device page of the calling process before a kernel
/// store, mirroring the demand-paging arm of the user trap handler. A page that
/// was never touched (typically freshly extended heap after `fork`) has a VMA
/// but no leaf yet, so `translate` returns `None`.
fn resolve_demand_page(root: usize, va: usize) -> bool {
    #[cfg(all(paging, target_arch = "riscv64"))]
    {
        let thread = crate::scheduler::current_thread_ref();
        let Some(proc) = thread.process() else {
            return false;
        };
        let aspace = proc.address_space();
        if aspace.root_address().into_raw() != root {
            return false;
        }
        let Some(vma) = aspace.find_containing(va) else {
            return false;
        };
        if !(vma.flags().contains(crate::mm::MemFlags::ANONYMOUS) || vma.backing().is_device()) {
            return false;
        }
        aspace.demand_page(va, vma)
    }
    #[cfg(not(all(paging, target_arch = "riscv64")))]
    {
        let _ = (root, va);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::address_space::AddressSpace;
    use blueos_test_macro::test;

    const PAGE: usize = 4096;

    /// A two-page user stack is the cheapest mapped, user-accessible range the
    /// unit-test build can produce without a loader.
    fn stack() -> (AddressSpace, usize, usize) {
        let aspace = AddressSpace::new().unwrap();
        let layout = aspace
            .init_user_stack(2 * PAGE)
            .expect("stack allocation needs the buddy allocator");
        let root = aspace.root_address().into_raw();
        (aspace, root, layout.bottom())
    }

    #[test]
    fn copy_round_trips_through_a_user_page() {
        let (_aspace, root, bottom) = stack();
        copy_to_user(root, bottom, b"blue kernel").unwrap();

        let mut read_back = [0u8; 11];
        copy_from_user(root, &mut read_back, bottom).unwrap();
        assert_eq!(&read_back, b"blue kernel");
    }

    #[test]
    fn a_copy_straddling_two_pages_keeps_its_order() {
        let (_aspace, root, bottom) = stack();
        // Four bytes short of the page boundary, so the transfer leaves the
        // first page and continues in the second.
        let straddle = bottom + PAGE - 4;
        copy_to_user(root, straddle, b"0123456789").unwrap();

        let mut out = [0u8; 10];
        copy_from_user(root, &mut out, straddle).unwrap();
        assert_eq!(&out, b"0123456789");
    }

    #[test]
    fn the_stack_guard_page_is_not_user_memory() {
        let (aspace, root, _bottom) = stack();
        let mut one = [0u8; 1];
        let guard = aspace.user_stack().unwrap().guard_start();
        assert_eq!(
            copy_from_user(root, &mut one, guard),
            Err(error::code::EFAULT)
        );
        assert_eq!(copy_to_user(root, guard, b"x"), Err(error::code::EFAULT));
    }

    #[test]
    fn a_string_is_copied_without_its_terminator() {
        let (_aspace, root, bottom) = stack();
        copy_to_user(root, bottom, b"/dev/fb0\0").unwrap();

        let mut path = [0u8; 32];
        let len = copy_string_from_user(root, &mut path, bottom).unwrap();
        assert_eq!(len, 8);
        assert_eq!(&path[..len], b"/dev/fb0");
    }

    #[test]
    fn a_string_that_does_not_fit_is_rejected() {
        let (_aspace, root, bottom) = stack();
        copy_to_user(root, bottom, b"/dev/fb0\0").unwrap();

        let mut small = [0u8; 4];
        assert_eq!(
            copy_string_from_user(root, &mut small, bottom),
            Err(error::code::ENAMETOOLONG)
        );
    }

    #[test]
    fn a_string_may_terminate_on_the_next_page() {
        let (_aspace, root, bottom) = stack();
        let straddle = bottom + PAGE - 4;
        copy_to_user(root, straddle, b"tail\0").unwrap();

        let mut path = [0u8; 16];
        let len = copy_string_from_user(root, &mut path, straddle).unwrap();
        assert_eq!(len, 4);
        assert_eq!(&path[..len], b"tail");
    }

    #[test]
    fn a_string_without_a_nul_in_the_first_page_continues() {
        let (_aspace, root, bottom) = stack();
        let straddle = bottom + PAGE - 4;
        copy_to_user(root, straddle, b"abcdtail\0").unwrap();

        let mut path = [0u8; 16];
        let len = copy_string_from_user(root, &mut path, straddle).unwrap();
        assert_eq!(len, 8);
        assert_eq!(&path[..len], b"abcdtail");
    }

    #[test]
    fn empty_transfers_do_not_touch_the_address_space() {
        let (aspace, root, bottom) = stack();
        assert!(copy_from_user(root, &mut [][..], bottom).is_ok());
        assert!(copy_to_user(root, bottom, &[]).is_ok());
        assert_eq!(aspace.count(), 2);
    }
}
