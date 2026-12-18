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

//! `getrandom` — fill a caller buffer from the kernel's entropy source.
//!
//! The source is virtio-rng when the transport was discovered, and a
//! counter-based fallback otherwise (see `devices::virtio::random_bytes`), so
//! the call never fails for want of a device: `std` seeds its hash maps from it
//! and a JS engine seeds its PRNG from it, and both treat a failure as fatal.
//!
//! The buffer is a user address. On RV64 that address means nothing to the
//! kernel, so the bytes are staged in a kernel chunk and copied through the
//! caller's page table; on aarch64 the kernel keeps the user table live and the
//! copy is a plain `copy_nonoverlapping`.

use crate::syscall_handlers::Context;
use libc::{c_uint, c_void};

/// Largest chunk staged on the kernel stack per copy.
const CHUNK: usize = 256;

#[cfg(all(paging, target_arch = "riscv64"))]
fn copy_out(root: usize, dst: usize, src: &[u8]) -> Result<(), isize> {
    crate::mm::user_access::copy_to_user(root, dst, src).map_err(|e| e.to_errno() as isize)
}

#[cfg(not(all(paging, target_arch = "riscv64")))]
fn copy_out(_root: usize, dst: usize, src: &[u8]) -> Result<(), isize> {
    // SAFETY: the caller's buffer is writable user memory in this configuration
    // (the kernel dereferences user pointers directly here).
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), dst as *mut u8, src.len());
    }
    Ok(())
}

#[cfg(all(paging, target_arch = "riscv64"))]
fn caller_root() -> Result<usize, isize> {
    crate::mm::user_access::current_root().map_err(|_| -(libc::EFAULT as isize))
}

#[cfg(not(all(paging, target_arch = "riscv64")))]
fn caller_root() -> Result<usize, isize> {
    Ok(0)
}

fn fill(root: usize, buf: usize, buflen: usize, flags: c_uint) -> isize {
    // Only the blocking variant exists; any other flag would ask for semantics
    // this kernel cannot honour.
    if flags != 0 {
        return -(libc::EINVAL as isize);
    }
    if buflen == 0 {
        return 0;
    }
    if buf == 0 || buf.checked_add(buflen).is_none() {
        return -(libc::EFAULT as isize);
    }

    let mut chunk = [0u8; CHUNK];
    let mut done = 0usize;
    while done < buflen {
        let n = core::cmp::min(CHUNK, buflen - done);
        crate::devices::virtio::random_bytes(&mut chunk[..n]);
        if let Err(errno) = copy_out(root, buf + done, &chunk[..n]) {
            return errno;
        }
        done += n;
    }
    buflen as isize
}

/// Direct-call entry used by `bk_syscall!` in `syscall_mode = "dsc"` builds.
pub fn handle(buf: *mut c_void, buflen: usize, flags: c_uint) -> isize {
    match caller_root() {
        Ok(root) => fill(root, buf as usize, buflen, flags),
        Err(errno) => errno,
    }
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, buf, usize);
    map_args!(ctx.args, 1, buflen, usize);
    map_args!(ctx.args, 2, flags, c_uint);
    match caller_root() {
        Ok(root) => fill(root, buf, buflen, flags) as usize,
        Err(errno) => errno as usize,
    }
}
