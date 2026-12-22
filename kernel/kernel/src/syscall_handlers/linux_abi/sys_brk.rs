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

//! `brk(2)`: move the program break.
//!
//! The heap is a plain anonymous reservation that grows and shrinks inside the
//! caller's address space, so this handler is only the syscall plumbing: it
//! resolves the calling process and hands the request to
//! [`AddressSpace::brk`](crate::mm::address_space::AddressSpace::brk), which
//! owns the base/current bookkeeping.
//!
//! Before this entry existed the arm was `todo!()`, so the first `malloc` in a
//! Linux ABI program panicked the kernel instead of failing. Boards without the
//! RV64 release path answer `ENOSYS` rather than pretending to move a break the
//! paging code there cannot hand back.

use crate::syscall_handlers::Context;

/// `brk(2)`: set the program break to `heap_end`, returning the resulting break
/// or a negative errno. `heap_end == 0` queries the current break.
#[cfg(all(paging, target_arch = "riscv64"))]
pub fn do_brk(heap_end: usize) -> isize {
    use crate::{error, scheduler};

    let thread = scheduler::current_thread_ref();
    let Some(proc) = thread.process() else {
        return error::code::EINVAL.to_errno() as isize;
    };
    match proc.address_space().brk(heap_end) {
        Ok(brk) => brk as isize,
        Err(e) => e.to_errno() as isize,
    }
}

/// See the RV64 implementation above for the contract; this is the stub for
/// boards whose paging code has no releasable anonymous pages.
#[cfg(not(all(paging, target_arch = "riscv64")))]
pub fn do_brk(_heap_end: usize) -> isize {
    crate::error::code::ENOSYS.to_errno() as isize
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, val, usize);
    do_brk(val) as usize
}
