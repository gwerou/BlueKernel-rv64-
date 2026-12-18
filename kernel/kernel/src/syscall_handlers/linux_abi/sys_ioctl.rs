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

//! `ioctl(2)` — device control through a user pointer.
//!
//! Only the requests whose argument is a struct are staged: termios and the
//! fbdev `FBIO*` family. `TCGETS` writes a termios out to
//! the caller and the three `TCSETS*` variants read one in; both directions
//! cross the page walk instead of being dereferenced, which is what makes the
//! call legal on RV64, where a user address means nothing to the kernel.
//!
//! Everything else is forwarded with the argument untouched: no other request
//! this kernel serves today takes a pointer a user can name.

use crate::{devices::tty::termios::Termios, error, mm::user_access, syscall_handlers::Context};

/// Get the current terminal settings into the argument.
const TCGETS: u32 = 0x5401;
/// Set the terminal settings from the argument.
const TCSETS: u32 = 0x5402;
/// As [`TCSETS`], after the output queue drains.
const TCSETSW: u32 = 0x5403;
/// As [`TCSETSW`], also discarding queued input.
const TCSETSF: u32 = 0x5404;

/// Words in the stage buffer: [`Termios`] is 36 bytes, this rounds up so the
/// buffer keeps the struct's four-byte alignment.
const STAGE_WORDS: usize = 10;

/// # Errors
/// - [`error::code::EINVAL`] — a termios request has a null argument, or the
///   calling thread has no process.
/// - [`error::code::EFAULT`] — the argument leaves user-writable memory.
/// - Whatever the driver reports.
pub fn do_ioctl(fd: i32, request: usize, arg: usize) -> isize {
    let cmd = request as u32;
    if super::super::fb_ioctl::is_framebuffer_request(cmd) {
        let root = match user_access::current_root() {
            Ok(root) => root,
            Err(e) => return e.to_errno() as isize,
        };
        return super::super::fb_ioctl::dispatch(root, fd, request as u64, arg);
    }
    let staged = matches!(cmd, TCGETS | TCSETS | TCSETSW | TCSETSF);
    if !staged {
        return super::super::vfs_syscalls::ioctl(fd, request as _, arg as *mut _) as isize;
    }
    if arg == 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    // SAFETY: a plain array is valid for writes of its own size, and the driver
    // only ever sees `size_of::<Termios>()` bytes of it.
    let mut stage = [0u32; STAGE_WORDS];
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(
            stage.as_mut_ptr() as *mut u8,
            core::mem::size_of::<Termios>(),
        )
    };
    if cmd != TCGETS
        && let Err(e) = user_access::copy_from_user(root, bytes, arg)
    {
        return e.to_errno() as isize;
    }
    let ret = super::super::vfs_syscalls::ioctl(fd, request as _, stage.as_mut_ptr().cast());
    if ret != 0 {
        return ret as isize;
    }
    if cmd == TCGETS
        && let Err(e) = user_access::copy_to_user(root, arg, bytes)
    {
        return e.to_errno() as isize;
    }
    0
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, fd, i32);
    map_args!(ctx.args, 1, request, usize);
    map_args!(ctx.args, 2, arg, usize);
    do_ioctl(fd, request, arg) as usize
}
