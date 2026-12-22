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

//! The handful of libc symbols the self-contained `/bin` images need.
//!
//! These programs link no libc: the shell forks them out of an image that
//! carries only their own code. LLVM still lowers struct initialization to
//! `memset`, copies to `memcpy`/`memmove`, slice comparisons to `memcmp`, and
//! NUL scans to `strlen`, so the image has to define all five or the link
//! fails.

use core::ffi::c_char;

/// `memset(3)`: fill `len` bytes at `dst` with `value`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memset(dst: *mut u8, value: core::ffi::c_int, len: usize) -> *mut u8 {
    let mut index = 0usize;
    while index < len {
        // SAFETY: the caller guarantees `dst` is valid for `len` bytes.
        unsafe { core::ptr::write_volatile(dst.add(index), value as u8) };
        index += 1;
    }
    dst
}

/// `memcpy(3)`: copy `len` bytes; the ranges must not overlap.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcpy(dst: *mut u8, src: *const u8, len: usize) -> *mut u8 {
    let mut index = 0usize;
    while index < len {
        // SAFETY: both ranges are valid for `len` bytes and disjoint.
        unsafe {
            core::ptr::write_volatile(dst.add(index), core::ptr::read_volatile(src.add(index)))
        };
        index += 1;
    }
    dst
}

/// `memmove(3)`: like `memcpy`, but tolerates overlap.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memmove(dst: *mut u8, src: *const u8, len: usize) -> *mut u8 {
    if (dst as usize) <= (src as usize) {
        // SAFETY: forwarded contract; forward copy is safe when dst is below src.
        return unsafe { memcpy(dst, src, len) };
    }
    let mut index = len;
    while index > 0 {
        index -= 1;
        // SAFETY: same range, walked backwards.
        unsafe {
            core::ptr::write_volatile(dst.add(index), core::ptr::read_volatile(src.add(index)))
        };
    }
    dst
}

/// `strlen(3)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn strlen(s: *const c_char) -> usize {
    let bytes = s.cast::<u8>();
    let mut len = 0usize;
    while unsafe { core::ptr::read_volatile(bytes.add(len)) } != 0 {
        len += 1;
    }
    len
}

/// `memcmp(3)`: compare `len` bytes of `lhs` and `rhs` as unsigned chars.
///
/// Returns a negative/zero/positive value according to the first differing
/// byte pair, like the C library.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcmp(lhs: *const u8, rhs: *const u8, len: usize) -> core::ffi::c_int {
    let mut index = 0usize;
    while index < len {
        // SAFETY: both ranges are valid for `len` bytes.
        let (a, b) = unsafe { (*lhs.add(index), *rhs.add(index)) };
        if a != b {
            return a as core::ffi::c_int - b as core::ffi::c_int;
        }
        index += 1;
    }
    0
}
