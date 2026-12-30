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

// The current flat backend allocates through kernel syscalls. This libc owns
// no separate heap metadata; blocks remain compatible across this API family.
use crate::errno::ERRNO;
#[cfg(not(syscall_mode = "linux_abi"))]
use blueos_header::syscalls::NR::{AllocMem, FreeMem, ReallocMem};
use blueos_scal::bk_syscall;
#[cfg(syscall_mode = "linux_abi")]
use blueos_scal::LinuxSysno;
use core::{alloc::Layout, ptr};
use libc::{c_int, c_void, size_t, EINVAL, ENOMEM};

// Cover fundamental C alignment, including long double, on current ELF ABIs.
// Rust std also relies on malloc/realloc providing its system minimum alignment.
const MALLOC_ALIGNMENT: usize = 16;

// The Linux ABI has no `AllocMem`/`FreeMem`/`ReallocMem`: the kernel only
// hands out memory through `mmap` and takes it back through `munmap`. Each
// Linux allocation therefore carries its mapping base, mapping length and
// user size in a 32-byte header placed immediately before the pointer the
// caller receives. 32 bytes keeps the returned pointer 16-byte aligned when
// the mapping base is page aligned (it is), and is large enough to leave
// room for the header when the caller asks for a larger alignment.
#[cfg(syscall_mode = "linux_abi")]
const LINUX_HEADER_SIZE: usize = 32;
#[cfg(syscall_mode = "linux_abi")]
const LINUX_PAGE_SIZE: usize = 4096;
#[cfg(syscall_mode = "linux_abi")]
const PROT_READ: usize = 1;
#[cfg(syscall_mode = "linux_abi")]
const PROT_WRITE: usize = 1 << 1;
#[cfg(syscall_mode = "linux_abi")]
const MAP_PRIVATE: usize = 1 << 1;
#[cfg(syscall_mode = "linux_abi")]
const MAP_ANONYMOUS: usize = 1 << 5;

/// Round `value` up to a multiple of `align` (a power of two), or `None` on
/// overflow.
#[cfg(syscall_mode = "linux_abi")]
fn align_up(value: usize, align: usize) -> Option<usize> {
    value.checked_add(align - 1).map(|v| v & !(align - 1))
}

/// Map anonymous zeroed memory, or `None` with errno set.
#[cfg(syscall_mode = "linux_abi")]
fn linux_map(len: usize) -> Option<*mut u8> {
    let ret = bk_syscall!(
        LinuxSysno::Mmap as usize,
        0usize,
        len,
        PROT_READ | PROT_WRITE,
        MAP_PRIVATE | MAP_ANONYMOUS,
        -1isize,
        0usize
    ) as isize;
    if ret <= 0 {
        ERRNO.set(ENOMEM);
        return None;
    }
    Some(ret as usize as *mut u8)
}

/// One Linux-backed allocation of at least `size` bytes with `align`.
/// Returns null on failure. `size` must be non-zero and `align` a power of
/// two.
#[cfg(syscall_mode = "linux_abi")]
unsafe fn linux_allocate(align: usize, size: usize) -> *mut c_void {
    let align = align.max(MALLOC_ALIGNMENT);
    let Some(extra) = align_up(LINUX_HEADER_SIZE + align - 1, align) else {
        ERRNO.set(ENOMEM);
        return ptr::null_mut();
    };
    let Some(body) = size.checked_add(extra) else {
        ERRNO.set(ENOMEM);
        return ptr::null_mut();
    };
    let Some(len) = align_up(body, LINUX_PAGE_SIZE) else {
        ERRNO.set(ENOMEM);
        return ptr::null_mut();
    };
    let Some(base) = linux_map(len) else {
        return ptr::null_mut();
    };
    let base_addr = base as usize;
    let Some(aligned) = align_up(base_addr + LINUX_HEADER_SIZE, align) else {
        let _ = bk_syscall!(LinuxSysno::Munmap as usize, base_addr, len);
        ERRNO.set(ENOMEM);
        return ptr::null_mut();
    };
    let header = (aligned - LINUX_HEADER_SIZE) as *mut usize;
    // SAFETY: the mapping spans at least `LINUX_HEADER_SIZE` bytes before
    // `aligned` and at least `size` bytes after it.
    unsafe {
        header.write(base_addr);
        header.add(1).write(len);
        header.add(2).write(size);
        header.add(3).write(0);
    }
    aligned as *mut c_void
}

/// Allocate without modifying errno. Failure leaves the output unchanged.
///
/// # Safety
/// output must name an exclusive writable pointer slot. On success the caller
/// owns size uninitialized bytes, to be released through this allocator family.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn posix_memalign(
    output: *mut *mut c_void,
    align: size_t,
    size: size_t,
) -> c_int {
    if output.is_null() || !align.is_power_of_two() || align < size_of::<*mut c_void>() {
        return EINVAL;
    }
    if Layout::from_size_align(size, align).is_err() {
        return ENOMEM;
    }
    if size == 0 {
        // SAFETY: the `# Safety` contract above guarantees `output` is a valid
        // writable pointer slot; it was also checked non-null at entry.
        unsafe { output.write(ptr::null_mut()) };
        return 0;
    }
    #[cfg(syscall_mode = "linux_abi")]
    {
        // SAFETY: `size` is non-zero and `align` was validated to be a power
        // of two of at least pointer size; `output` is a valid writable slot.
        let block = unsafe { linux_allocate(align, size) };
        if block.is_null() {
            return ENOMEM;
        }
        // SAFETY: `output` is a valid exclusive pointer slot per the contract.
        unsafe { output.write(block) };
        return 0;
    }
    #[cfg(not(syscall_mode = "linux_abi"))]
    {
        // SAFETY: `output` is a valid exclusive pointer slot per the contract, and
        // `size`/`align` were validated for the kernel allocator, which writes the
        // new block's address through `output`.
        if bk_syscall!(AllocMem, output, size, align) != 0 {
            return ENOMEM;
        }
        0
    }
}

/// Release an allocation; NULL is accepted.
///
/// # Safety
/// ptr must be null or a live base returned by this allocator family, with
/// exclusive ownership and no subsequent access through the released pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn free(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    #[cfg(syscall_mode = "linux_abi")]
    {
        // SAFETY: `ptr` is a live base from `linux_allocate`, so the 32 bytes
        // before it hold the mapping base and length written there.
        let header = unsafe {
            ptr.cast::<usize>()
                .sub(LINUX_HEADER_SIZE / size_of::<usize>())
        };
        let base = unsafe { header.read() };
        let len = unsafe { header.add(1).read() };
        let _ = bk_syscall!(LinuxSysno::Munmap as usize, base, len);
    }
    #[cfg(not(syscall_mode = "linux_abi"))]
    {
        bk_syscall!(FreeMem, ptr);
    }
}

/// Allocate uninitialized bytes, or return NULL for zero size or failure.
///
/// # Safety
/// A returned block must be initialized before read, accessed within size,
/// and eventually released using this allocator family.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn malloc(size: size_t) -> *mut c_void {
    // SAFETY: forwarding the caller's contract; `MALLOC_ALIGNMENT` is a power of
    // two, so `memalign` needs no additional precondition beyond `size`.
    unsafe { memalign(MALLOC_ALIGNMENT, size) }
}

/// Allocate zeroed bytes; an overflowing element count fails with ENOMEM.
///
/// # Safety
/// A returned block owns count * size bytes and must eventually be freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calloc(count: size_t, size: size_t) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        ERRNO.set(ENOMEM);
        return ptr::null_mut();
    };
    // SAFETY: `total` is the checked product, so this forwards a valid size to
    // `malloc`, whose returned block owns `total` bytes onward.
    let block = unsafe { malloc(total) };
    if !block.is_null() {
        // SAFETY: `malloc(total)` returned a live block of at least `total`
        // bytes, and the null check above excludes the failure case; zeroing
        // the whole block stays in bounds.
        unsafe { ptr::write_bytes(block.cast::<u8>(), 0, total) };
    }
    block
}

/// Allocate with any nonzero power-of-two alignment; failure sets errno.
///
/// # Safety
/// A returned block owns size uninitialized bytes and must eventually be freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memalign(align: size_t, size: size_t) -> *mut c_void {
    if !align.is_power_of_two() {
        ERRNO.set(EINVAL);
        return ptr::null_mut();
    }
    let mut block = ptr::null_mut();
    // SAFETY: `block` is a live, exclusive stack slot; `align` was checked to be
    // a power of two, and the max with a pointer size keeps it valid for
    // `posix_memalign`, which only writes through the slot.
    let rc = unsafe { posix_memalign(&raw mut block, align.max(size_of::<*mut c_void>()), size) };
    if rc != 0 {
        ERRNO.set(rc);
    }
    block
}

/// Resize a block, preserving the smaller size's prefix. Failure preserves the
/// old allocation; size zero frees it. Only the kernel knows its old size.
///
/// # Safety
/// ptr must be null or an exclusively owned live base from this allocator
/// family. A successful resize invalidates every old pointer into the block.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn realloc(ptr: *mut c_void, size: size_t) -> *mut c_void {
    #[cfg(syscall_mode = "linux_abi")]
    {
        if ptr.is_null() {
            // SAFETY: forwarding a null pointer and a caller-owned size to
            // `malloc`, which needs no precondition beyond the size.
            return unsafe { malloc(size) };
        }
        if size == 0 {
            // SAFETY: `ptr` is a live base per this function's contract.
            unsafe { free(ptr) };
            return ptr::null_mut();
        }
        // SAFETY: `ptr` is a live base from `linux_allocate`; its header holds
        // the user size written when it was created.
        let header = unsafe {
            ptr.cast::<usize>()
                .sub(LINUX_HEADER_SIZE / size_of::<usize>())
        };
        let old_size = unsafe { header.add(2).read() };
        // SAFETY: `old_size` is the size of the live block `ptr`.
        let fresh = unsafe { malloc(size) };
        if fresh.is_null() {
            return ptr::null_mut();
        }
        let copy = old_size.min(size);
        // SAFETY: `fresh` is a new block of `size` bytes and `ptr` is a live
        // block of at least `copy` bytes; the ranges do not overlap.
        unsafe { ptr::copy_nonoverlapping(ptr.cast::<u8>(), fresh.cast::<u8>(), copy) };
        // SAFETY: `ptr` is a live base and is no longer used after the copy.
        unsafe { free(ptr) };
        return fresh;
    }
    #[cfg(not(syscall_mode = "linux_abi"))]
    {
        let mut moved = ptr::null_mut();
        // SAFETY: `ptr` satisfies the `# Safety` contract above (null or an
        // exclusively owned live base), `moved` is a writable slot, and the kernel
        // preserves the old allocation when the resize fails.
        if bk_syscall!(ReallocMem, &raw mut moved, ptr, size, MALLOC_ALIGNMENT) != 0 {
            ERRNO.set(ENOMEM);
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    #[test]
    fn posix_alignment_failure_preserves_output_and_errno() {
        let sentinel = ptr::dangling_mut::<c_void>();
        let mut block = sentinel;
        ERRNO.set(libc::EBUSY);
        for align in [0, 3, size_of::<*mut c_void>() / 2] {
            assert_eq!(unsafe { posix_memalign(&raw mut block, align, 64) }, EINVAL);
            assert_eq!(block, sentinel);
            assert_eq!(ERRNO.get(), libc::EBUSY);
        }
        assert_eq!(
            unsafe { posix_memalign(&raw mut block, MALLOC_ALIGNMENT, usize::MAX) },
            ENOMEM
        );
        assert_eq!(block, sentinel);
        assert_eq!(ERRNO.get(), libc::EBUSY);
        assert_eq!(
            unsafe { posix_memalign(&raw mut block, MALLOC_ALIGNMENT, 0) },
            0
        );
        assert!(block.is_null());
    }

    #[test]
    fn calloc_checks_overflow_and_zeroes_storage() {
        unsafe {
            // Force the exported C entry point rather than allocator-call folding.
            let allocate = core::hint::black_box(
                calloc as unsafe extern "C" fn(size_t, size_t) -> *mut c_void,
            );
            assert!(allocate(usize::MAX / 2 + 1, 2).is_null());
            assert_eq!(ERRNO.get(), ENOMEM);
            let block = calloc(32, 3).cast::<u8>();
            assert!(!block.is_null());
            assert!(block.addr().is_multiple_of(MALLOC_ALIGNMENT));
            assert!(core::slice::from_raw_parts(block, 96)
                .iter()
                .all(|byte| *byte == 0));
            free(block.cast());
        }
    }

    #[test]
    fn realloc_preserves_prefix_alignment_and_failed_allocation() {
        unsafe {
            let block = malloc(24).cast::<u8>();
            assert!(!block.is_null());
            for index in 0..24 {
                block.add(index).write(index as u8);
            }
            let moved = realloc(block.cast(), 4096).cast::<u8>();
            assert!(!moved.is_null());
            assert!(moved.addr().is_multiple_of(MALLOC_ALIGNMENT));
            for index in 0..24 {
                assert_eq!(moved.add(index).read(), index as u8);
            }
            assert!(realloc(moved.cast(), core::hint::black_box(usize::MAX)).is_null());
            assert_eq!(ERRNO.get(), ENOMEM);
            for index in 0..24 {
                assert_eq!(moved.add(index).read(), index as u8);
            }
            let shrunk = realloc(moved.cast(), 8).cast::<u8>();
            assert!(!shrunk.is_null());
            for index in 0..8 {
                assert_eq!(shrunk.add(index).read(), index as u8);
            }
            assert!(realloc(shrunk.cast(), 0).is_null());
            let fresh = realloc(ptr::null_mut(), 32);
            assert!(!fresh.is_null());
            free(fresh);
        }
    }

    #[test]
    fn memalign_supports_small_and_extended_alignments() {
        unsafe {
            for align in [1, 2, 64, 4096] {
                let block = memalign(align, 17);
                assert!(!block.is_null());
                assert!(block.addr().is_multiple_of(align));
                free(block);
            }
            assert!(memalign(3, 17).is_null());
            assert_eq!(ERRNO.get(), EINVAL);
        }
    }
}
