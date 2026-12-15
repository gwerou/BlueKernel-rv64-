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

//! `close(2)` — release a descriptor owned by the calling process.
//!
//! The descriptor table belongs to the process, not the thread, so this is the
//! same release the native ABI performs. Closing a descriptor that is not open
//! reports `EBADF` and leaves the table untouched.

use crate::syscall_handlers::Context;

pub fn do_close(fd: i32) -> isize {
    super::super::vfs_syscalls::close(fd) as isize
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, fd, i32);
    do_close(fd) as usize
}
