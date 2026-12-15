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

//! `mmap` — reserve a range, anonymous or over a framebuffer.
//!
//! An anonymous mapping reserves addresses only: the fault path allocates and
//! zeroes each frame on first touch. This is the minimal POSIX subset the
//! fork+COW path needs.
//!
//! A descriptor that answers `FBIOGET_FSCREENINFO` is a framebuffer, and its
//! fixed info is the only thing standing between "the process has a descriptor"
//! and "the process can draw": `smem_start` and `smem_len` say which physical
//! bytes the range covers. The reservation records them, and the fault path
//! installs leaves over those frames instead of allocating. Generic
//! file-backed mappings are still unsupported and return `EINVAL`.

use crate::syscall_handlers::Context;

// --- Linux mmap constants (RV64 ABI). ---
const PROT_NONE: usize = 0;
const PROT_READ: usize = 1;
const PROT_WRITE: usize = 2;
const PROT_EXEC: usize = 4;

const MAP_SHARED: usize = 1;
const MAP_PRIVATE: usize = 2;
const MAP_ANONYMOUS: usize = 0x20;
const MAP_FIXED: usize = 0x10;

const MAP_FAILED: isize = -1;

#[inline]
pub fn do_mmap(
    addr: usize,
    length: usize,
    prot: usize,
    flags: usize,
    fd: i32,
    offset: isize,
) -> isize {
    use crate::{
        error,
        mm::{address_space::MMAP_MIN_DEFAULT, MemFlags},
        scheduler,
    };

    // --- A descriptor means the caller wants its memory, not fresh pages. ---
    if fd != -1 {
        return map_framebuffer(addr, length, prot, flags, fd, offset);
    }
    if flags & MAP_ANONYMOUS == 0 || flags & MAP_PRIVATE == 0 {
        return error::code::EINVAL.to_errno() as isize;
    }

    // --- Length must be page-aligned and non-zero. ---
    let page_size = MMAP_MIN_DEFAULT;
    if length == 0 || length & (page_size - 1) != 0 {
        return error::code::EINVAL.to_errno() as isize;
    }

    // --- Translate `prot` into kernel `MemFlags`. ---
    if prot == PROT_NONE {
        return error::code::EINVAL.to_errno() as isize;
    }
    let mut kflags = MemFlags::ANONYMOUS;
    if prot & PROT_READ != 0 {
        kflags |= MemFlags::READ;
    }
    if prot & PROT_WRITE != 0 {
        kflags |= MemFlags::WRITE;
    }
    if prot & PROT_EXEC != 0 {
        kflags |= MemFlags::EXECUTE;
    }

    let thread = scheduler::current_thread_ref();
    let proc = match thread.process() {
        Some(p) => p,
        None => return error::code::EINVAL.to_errno() as isize,
    };

    // Pick a VA.  MAP_FIXED forces `addr` (after page-align); otherwise
    // `reserve(start, end, flags)` already auto-allows any page-aligned start
    // ≥ mmap_min, so we use `mmap_min` here.
    let aspace = proc.address_space();
    let start = if flags & MAP_FIXED != 0 {
        let aligned = addr & !(page_size - 1);
        if aligned != addr {
            return error::code::EINVAL.to_errno() as isize;
        }
        aligned
    } else {
        aspace.mmap_min()
    };
    let end = match start.checked_add(length) {
        Some(e) => e,
        None => return error::code::EINVAL.to_errno() as isize,
    };

    match aspace.reserve(start, end, kflags) {
        Ok(_vma) => start as isize,
        Err(e) => {
            crate::kearly_println!(
                "sys_mmap: reserve failed (start=0x{:x}, len=0x{:x}, flags={:x}): {:?}",
                start,
                length,
                kflags.bits(),
                e,
            );
            MAP_FAILED
        }
    }
}

/// Map a framebuffer's physical memory into the calling process.
///
/// The framing is deliberately narrow: `MAP_SHARED` only (a private copy of a
/// scanout buffer would draw nowhere), `MAP_ANONYMOUS` rejected, and the range
/// has to sit inside `smem_len`. The descriptor is probed with
/// `FBIOGET_FSCREENINFO` rather than by type — a device that can describe its
/// memory is exactly what this mapping needs, and nothing else has to know
/// which driver answered.
fn map_framebuffer(
    addr: usize,
    length: usize,
    prot: usize,
    flags: usize,
    fd: i32,
    offset: isize,
) -> isize {
    use crate::{
        devices::framebuffer::FramebufferFixedInfo,
        error,
        mm::{address_space::MMAP_MIN_DEFAULT, MemFlags},
        scheduler,
    };

    if flags & MAP_SHARED == 0 || flags & MAP_ANONYMOUS != 0 || prot == PROT_NONE {
        return error::code::EINVAL.to_errno() as isize;
    }
    let page_size = MMAP_MIN_DEFAULT;
    if length == 0 || !length.is_multiple_of(page_size) {
        return error::code::EINVAL.to_errno() as isize;
    }
    if offset < 0 || !(offset as usize).is_multiple_of(page_size) {
        return error::code::EINVAL.to_errno() as isize;
    }

    let thread = scheduler::current_thread_ref();
    let Some(proc) = thread.process() else {
        return error::code::EINVAL.to_errno() as isize;
    };
    let ops = {
        crate::vfs::syscalls::current_fd!(fd_manager, err: error::code::EBADF.to_errno() as isize);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return error::code::EBADF.to_errno() as isize,
        }
    };

    // The fixed info is read into kernel memory: the driver's ioctl writes
    // through the pointer it is given, and this one never leaves the stack.
    let mut fixed = FramebufferFixedInfo::default();
    if ops
        .ioctl(libc::FBIOGET_FSCREENINFO, &mut fixed as *mut _ as usize)
        .is_err()
    {
        return error::code::EINVAL.to_errno() as isize;
    }

    let frame_base = fixed.smem_start as usize;
    let frame_len = fixed.smem_len as usize;
    let offset = offset as usize;
    let Some(last) = offset.checked_add(length) else {
        return error::code::EINVAL.to_errno() as isize;
    };
    if last > frame_len {
        return error::code::EINVAL.to_errno() as isize;
    }
    let Some(phys) = frame_base.checked_add(offset) else {
        return error::code::EINVAL.to_errno() as isize;
    };

    let mut kflags = MemFlags::READ;
    if prot & PROT_WRITE != 0 {
        kflags |= MemFlags::WRITE;
    }
    if prot & PROT_EXEC != 0 {
        kflags |= MemFlags::EXECUTE;
    }

    let aspace = proc.address_space();
    let start = if flags & MAP_FIXED != 0 {
        let aligned = addr & !(page_size - 1);
        if aligned != addr {
            return error::code::EINVAL.to_errno() as isize;
        }
        aligned
    } else {
        aspace.mmap_min()
    };
    let Some(end) = start.checked_add(length) else {
        return error::code::EINVAL.to_errno() as isize;
    };

    match aspace.reserve_device(start, end, kflags, phys) {
        Ok(_) => start as isize,
        Err(e) => {
            crate::kearly_println!(
                "sys_mmap: device reservation failed (start=0x{:x}, len=0x{:x}, phys=0x{:x}): {:?}",
                start,
                length,
                phys,
                e,
            );
            MAP_FAILED
        }
    }
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, addr, usize);
    map_args!(ctx.args, 1, length, usize);
    map_args!(ctx.args, 2, prot, usize);
    map_args!(ctx.args, 3, flags, usize);
    map_args!(ctx.args, 4, fd, i32);
    map_args!(ctx.args, 5, offset, isize);
    do_mmap(addr, length, prot, flags, fd, offset) as usize
}
