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

//! `sched_getaffinity(2)` and `sched_setaffinity(2)` on the Linux ABI.
//!
//! A Linux program asks how many CPUs it may run on by reading its affinity
//! mask (`sched_getaffinity`), which is what Rust's
//! `available_parallelism` and several thread pools do at startup. The
//! scheduler here runs every ready thread on any CPU, so the honest answer is
//! the mask of all online CPUs: one bit per `cpu_count()`. A set request
//! validates its mask and accepts it, since the scheduler has no per-thread
//! CPU restriction to enforce yet; the mask is capped to the first 64 CPUs,
//! which is the size one LP64 word can carry and more than this kernel runs.

use crate::{mm::user_access, syscall_handlers::Context};

/// Bytes in the affinity mask this handler exchanges; one LP64 word, enough
/// for 64 CPUs.
const MASK_BYTES: usize = 8;

/// `sched_getaffinity(pid, cpusetsize, mask)`.
pub fn do_sched_getaffinity(pid: i32, cpusetsize: usize, mask: usize) -> isize {
    if pid < 0 {
        return -libc::EINVAL as isize;
    }
    if cpusetsize < MASK_BYTES {
        return -libc::EINVAL as isize;
    }
    if mask == 0 {
        return -libc::EFAULT as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let online = crate::arch::cpu_count().min(MASK_BYTES * 8);
    let bits: u64 = if online >= 64 {
        u64::MAX
    } else {
        (1u64 << online) - 1
    };
    let bytes = bits.to_ne_bytes();
    if let Err(e) = user_access::copy_to_user(root, mask, &bytes) {
        return e.to_errno() as isize;
    }
    // A larger caller buffer is zeroed for the bytes beyond the CPUs this
    // kernel knows about, matching Linux's "rest of the mask is clear"
    // contract.
    if cpusetsize > MASK_BYTES {
        let zeros = [0u8; MASK_BYTES];
        let mut offset = MASK_BYTES;
        while offset < cpusetsize {
            let chunk = (cpusetsize - offset).min(MASK_BYTES);
            if let Err(e) = user_access::copy_to_user(root, mask + offset, &zeros[..chunk]) {
                return e.to_errno() as isize;
            }
            offset += chunk;
        }
    }
    0
}

/// `sched_setaffinity(pid, cpusetsize, mask)`.
pub fn do_sched_setaffinity(pid: i32, cpusetsize: usize, mask: usize) -> isize {
    if pid < 0 {
        return -libc::EINVAL as isize;
    }
    if cpusetsize < MASK_BYTES {
        return -libc::EINVAL as isize;
    }
    if mask == 0 {
        return -libc::EFAULT as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut bytes = [0u8; MASK_BYTES];
    if let Err(e) = user_access::copy_from_user(root, &mut bytes, mask) {
        return e.to_errno() as isize;
    }
    let requested = u64::from_ne_bytes(bytes);
    let online = crate::arch::cpu_count().min(MASK_BYTES * 8);
    let allowed = if online >= 64 {
        u64::MAX
    } else {
        (1u64 << online) - 1
    };
    if requested & allowed == 0 {
        return -libc::EINVAL as isize;
    }
    0
}

pub(crate) mod sys_sched_getaffinity {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, pid, i32);
        map_args!(ctx.args, 1, cpusetsize, usize);
        map_args!(ctx.args, 2, mask, usize);
        super::do_sched_getaffinity(pid, cpusetsize, mask) as usize
    }
}

pub(crate) mod sys_sched_setaffinity {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, pid, i32);
        map_args!(ctx.args, 1, cpusetsize, usize);
        map_args!(ctx.args, 2, mask, usize);
        super::do_sched_setaffinity(pid, cpusetsize, mask) as usize
    }
}
