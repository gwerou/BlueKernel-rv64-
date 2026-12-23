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

//! Clearing a frame that is about to become a user page.
//!
//! A demand fault's largest accounted cost is this clear: the probe in
//! [`crate::mm::fault_probe`] priced it at ~12 µs for 4 KiB in the release
//! profile, against ~2.9 µs for the whole allocation around it. That is
//! 340 MB/s, which is not a memory bound — it is one store per byte.
//!
//! `ptr::write_bytes` lowers to a `memset` call, and in a `no_std` kernel that
//! call is `compiler_builtins`' byte loop unless the optimiser decides to
//! widen it. Widening is exactly what `-Copt-level=z` is allowed to decline to
//! do, so the shape of this loop must not be left to the optimiser: it is
//! written out here, one 64-bit store per eight bytes.
//!
//! `write_volatile` on purpose. A plain loop of stores is a legal `memset`
//! again, and the compiler is free to put the byte loop back; volatile keeps
//! the 512 stores the code says it makes, which is the thing the measurement
//! is about.

use core::ptr;

/// The unit a page is cleared in.
const PAGE: usize = 4096;

/// Zero one page, eight bytes per store.
///
/// # Safety
///
/// `dst` must be the start of a writable mapping of at least [`PAGE`] bytes
/// that this hart may write without faulting, and it must be page-aligned so
/// the clear covers exactly the frame it is given. Callers reach this with the
/// kernel's direct map address of a freshly allocated frame, which satisfies
/// both.
pub(crate) unsafe fn zero_page(dst: *mut u8) {
    debug_assert_eq!(dst as usize & (PAGE - 1), 0, "a frame starts on a page");
    let words = dst as *mut u64;
    for index in 0..PAGE / 8 {
        // SAFETY: `index` stays inside the one page the caller promised, and a
        // page-aligned start keeps every eight-byte store inside it.
        unsafe { ptr::write_volatile(words.add(index), 0) };
    }
}
