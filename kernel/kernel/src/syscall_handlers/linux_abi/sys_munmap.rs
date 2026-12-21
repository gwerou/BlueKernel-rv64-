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

//! `munmap` — release a virtual-address range and its backing pages.
//!
//! Delegates to the shared [`crate::syscall_handlers::mmap::do_munmap`] that
//! also backs the BlueOS `Munmap` number: both ABIs unmask the same kernel
//! operation, and keeping one copy means the Linux-number table cannot drift
//! from the native one.

use crate::syscall_handlers::Context;

#[inline]
pub fn do_munmap(addr: usize, length: usize) -> isize {
    crate::syscall_handlers::mmap::do_munmap(addr, length) as isize
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, addr, usize);
    map_args!(ctx.args, 1, length, usize);
    do_munmap(addr, length) as usize
}
