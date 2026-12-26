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

//! The pixel pool a client fills and the compositor reads.
//!
//! `wl_shm` pools are the one place where the protocol's data does not cross
//! the socket: the client sends a descriptor and the bytes behind it, and both
//! ends then look at the same pages. That is what makes a buffer a buffer
//! rather than a copy per frame, and it is why this module is a thin wrapper
//! over `mmap` — the protocol work happens in [`crate::comp`], and what it
//! needs from here is a pointer and a length.

use core::ffi::c_void;

/// `mmap(2)` protection bits and flags, spelled out rather than taken from
/// `libc`: the target's C headers are newlib's, which does not publish them,
/// and the numbers are the ABI's, not a header's.
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

/// Map `size` bytes of `fd` shared, so a write on either end is seen on both.
///
/// `None` when the kernel refuses: a pool larger than memory, a descriptor
/// that is not a file, or a size of zero all end here rather than in a
/// compositor that would dereference a null pointer.
pub fn map(fd: i32, size: u32) -> Option<*mut u8> {
    if size == 0 {
        return None;
    }
    let base = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            size as usize,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd,
            0,
        )
    };
    // The C layer reports failure the way the ABI does, as `MAP_FAILED`: every
    // bit set, which is a negative address.
    if base as isize == -1 {
        return None;
    }
    Some(base as *mut u8)
}

/// Release a mapping made by [`map`].
///
/// # Safety
///
/// `base` must come from [`map`] with the same `size`, and no reference into
/// it may outlive the call.
pub unsafe fn unmap(base: *mut u8, size: usize) {
    if base.is_null() || size == 0 {
        return;
    }
    unsafe { libc::munmap(base as *mut c_void, size) };
}
