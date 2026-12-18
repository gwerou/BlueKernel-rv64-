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

//! `getrandom(2)`.
//!
//! `std` seeds its hash maps from this call and a JS engine seeds its PRNG
//! from it; both treat a failure as fatal, which is why the kernel answers from
//! virtio-rng when the transport exists and from a counter-based fallback when
//! it does not (see `devices::virtio::random_bytes`).

use blueos_header::syscalls::NR::GetRandom;
use blueos_scal::bk_syscall;
use libc::{c_uint, c_void, ssize_t};

/// Fill `buf` with `buflen` random bytes.
///
/// `flags` must be zero: the kernel serves the blocking variant only and
/// returns `EINVAL` for anything else.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getrandom(buf: *mut c_void, buflen: usize, flags: c_uint) -> ssize_t {
    bk_syscall!(GetRandom, buf, buflen, flags) as ssize_t
}
