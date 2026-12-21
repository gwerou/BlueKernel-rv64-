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

//! Framebuffer `ioctl` staging for a U-mode caller.
//!
//! `FBIOGET_{F,VS}CREENINFO` and `FBIOPUT_VSCREENINFO` take a pointer to a
//! struct, and [`crate::devices::framebuffer::FramebufferDevice`] writes or
//! reads it directly — that is correct for the kernel's own probe (a stack
//! pointer in M-mode) but not for a syscall argument: on RV64 the kernel runs
//! in M-mode, `satp` does not translate a kernel load or store, so handing the
//! driver a user address means it touches untranslated physical memory. The
//! request therefore stages through [`crate::mm::user_access`] like the termios
//! requests do, and the driver only ever sees this frame-local buffer.
//!
//! `FBIOPAN_DISPLAY` takes the same `fb_var_screeninfo`; its `yoffset` names
//! the frame the caller wants shown, and the driver flips the scanout to it
//! (a single-buffered device ignores the field and pushes its only frame). It
//! is staged in the "in" direction, so a caller that names an unmapped page is
//! refused instead of silently accepted.

use super::vfs_syscalls;
use crate::mm::user_access;
use libc::c_int;

/// `fb_fix_screeninfo` is 96 bytes on LP64 rv64 and 80 bytes on 32-bit targets.
pub const FBIOGET_FSCREENINFO: u32 = 0x4602;
/// `fb_var_screeninfo` is 160 bytes.
pub const FBIOGET_VSCREENINFO: u32 = 0x4600;
pub const FBIOPUT_VSCREENINFO: u32 = 0x4601;
pub const FBIOPAN_DISPLAY: u32 = 0x4606;
/// BlueKernel extension: transfer/flush one changed visible-frame rectangle.
pub const BKFBIO_FLUSH_RECT: u32 = 0x46F0;

#[cfg(target_pointer_width = "64")]
const FIXED_LEN: usize = 96;
#[cfg(target_pointer_width = "32")]
const FIXED_LEN: usize = 80;
const VAR_LEN: usize = 160;
const RECT_LEN: usize = 16;

/// Bytes staged for one request: the larger of the two fbdev structs.
#[repr(C, align(8))]
struct Stage([u8; VAR_LEN]);

/// True for the requests whose argument is an fbdev struct.
pub const fn is_framebuffer_request(cmd: u32) -> bool {
    matches!(
        cmd,
        FBIOGET_FSCREENINFO
            | FBIOGET_VSCREENINFO
            | FBIOPUT_VSCREENINFO
            | FBIOPAN_DISPLAY
            | BKFBIO_FLUSH_RECT
    )
}

/// Serve one fbdev `ioctl` through a kernel-side buffer.
///
/// `root` is the caller's page-table root, so the copies go through the walk
/// rather than a raw dereference. Returns 0 or `-errno`, the shape both syscall
/// paths already report.
pub fn dispatch(root: usize, fd: c_int, request: u64, arg: usize) -> isize {
    let cmd = request as u32;
    let (len, direction) = match cmd {
        FBIOGET_FSCREENINFO => (FIXED_LEN, Direction::Out),
        FBIOGET_VSCREENINFO => (VAR_LEN, Direction::Out),
        FBIOPUT_VSCREENINFO | FBIOPAN_DISPLAY => (VAR_LEN, Direction::In),
        BKFBIO_FLUSH_RECT => (RECT_LEN, Direction::In),
        _ => return -libc::EINVAL as isize,
    };
    if arg == 0 {
        return -libc::EFAULT as isize;
    }

    let mut stage = Stage([0u8; VAR_LEN]);
    // One pointer, two views: the copies need a slice and the driver needs the
    // raw address, and both have to name the same storage. Taking the slice
    // from the raw pointer (rather than borrowing the array) keeps the two
    // uses legal; the bound is `len <= VAR_LEN` by construction above.
    let ptr = stage.0.as_mut_ptr();
    // SAFETY: `stage` is `VAR_LEN` bytes and `len` is at most that.
    let bytes = unsafe { core::slice::from_raw_parts_mut(ptr, len) };

    if direction == Direction::In
        && let Err(e) = user_access::copy_from_user(root, bytes, arg)
    {
        return e.to_errno() as isize;
    }

    let ret = vfs_syscalls::ioctl(fd, request, ptr.cast()) as isize;
    if ret != 0 {
        return ret;
    }

    if direction == Direction::Out
        && let Err(e) = user_access::copy_to_user(root, arg, bytes)
    {
        return e.to_errno() as isize;
    }
    0
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    /// Driver writes the struct out to the caller.
    Out,
    /// Caller passes the struct in.
    In,
}
