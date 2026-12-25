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
        // Shared memory is a plain physical run and the framebuffer is a device
        // run; both map the same way, so the descriptor decides which.
        return match map_shared_memory(addr, length, prot, flags, fd, offset) {
            Some(result) => result,
            None => map_framebuffer(addr, length, prot, flags, fd, offset),
        };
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
    // PROT_NONE is a valid reservation: no access is granted and no page is
    // faulted in until an mprotect grants one.
    if prot & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0 {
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

    let aspace = proc.address_space();
    place(
        aspace,
        addr,
        length,
        flags,
        page_size,
        "anonymous",
        |start, end| aspace.reserve(start, end, kflags).map(|_| ()),
    )
}

/// How many times a placement retries after losing its hole to a sibling.
const PLACE_ATTEMPTS: usize = 8;

/// Reserve a `length`-byte range, choosing the address unless `MAP_FIXED` pins
/// it.
///
/// `mmap_min` is a floor, not a cursor: using it as the start of every mapping
/// meant the second call in a process collided with the first and came back
/// `EEXIST`. [`AddressSpace::find_free_range`] scans upward for the lowest hole
/// instead, which is what a program that maps twice actually expects.
///
/// Choosing and reserving take the state lock separately, so a sibling thread
/// can take the hole in between. `EEXIST` therefore means "look again" rather
/// than "failed" — but only for a placement; a pinned range that overlaps is a
/// real error and is reported as such. A handful of rounds is enough: each one
/// either succeeds or consumes one more hole, and a process this contended
/// should see the failure rather than spin.
fn place(
    aspace: &crate::mm::address_space::AddressSpace,
    addr: usize,
    length: usize,
    flags: usize,
    page_size: usize,
    kind: &'static str,
    mut reserve: impl FnMut(usize, usize) -> Result<(), crate::error::Error>,
) -> isize {
    let pinned = if flags & MAP_FIXED != 0 {
        let aligned = addr & !(page_size - 1);
        if aligned != addr {
            return crate::error::code::EINVAL.to_errno() as isize;
        }
        Some(aligned)
    } else {
        None
    };

    for _ in 0..PLACE_ATTEMPTS {
        let start = match pinned {
            Some(start) => start,
            None => match aspace.find_free_range(length, page_size) {
                Some(hole) => hole,
                None => {
                    crate::kearly_println!(
                        "sys_mmap: no free range of 0x{:x} bytes for {}",
                        length,
                        kind,
                    );
                    return crate::error::code::ENOMEM.to_errno() as isize;
                }
            },
        };
        let Some(end) = start.checked_add(length) else {
            return crate::error::code::EINVAL.to_errno() as isize;
        };
        match reserve(start, end) {
            Ok(()) => return start as isize,
            Err(e) if e == crate::error::code::EEXIST && pinned.is_none() => continue,
            Err(e) => {
                crate::kearly_println!(
                    "sys_mmap: {} reservation failed (start=0x{:x}, len=0x{:x}): {:?}",
                    kind,
                    start,
                    length,
                    e,
                );
                return MAP_FAILED;
            }
        }
    }
    crate::kearly_println!(
        "sys_mmap: {} placement lost {} holes in a row",
        kind,
        PLACE_ATTEMPTS,
    );
    MAP_FAILED
}

/// Map a framebuffer's physical memory into the calling process.
///
/// The framing is deliberately narrow: `MAP_SHARED` only (a private copy of a
/// scanout buffer would draw nowhere), `MAP_ANONYMOUS` rejected, and the range
/// has to sit inside `smem_len`. The descriptor is probed with
/// `FBIOGET_FSCREENINFO` rather than by type — a device that can describe its
/// memory is exactly what this mapping needs, and nothing else has to know
/// which driver answered.
/// Map a shared memory object into the calling process, or `None` when the
/// descriptor is not one.
///
/// This is the `MAP_SHARED` half of `memfd`: the object is a contiguous
/// physical run, so the range becomes a device-like VMA whose leaves point at
/// `base + offset` and no frame is ever allocated for the mapping. Two
/// processes mapping the same object get leaves to the same frames, which is
/// what makes the pixels one process writes visible to the other.
///
/// `MAP_SHARED` is required: a private copy would draw nowhere.
fn map_shared_memory(
    addr: usize,
    length: usize,
    prot: usize,
    flags: usize,
    fd: i32,
    offset: isize,
) -> Option<isize> {
    use crate::{
        error,
        mm::{address_space::MMAP_MIN_DEFAULT, MemFlags},
        scheduler,
    };

    let ops = {
        crate::vfs::syscalls::current_fd!(fd_manager, err: None);
        fd_manager.get_file_ops(fd)?
    };
    let (base, capacity) = ops.shared_region()?;

    let fail = |code: error::Error| Some(code.to_errno() as isize);
    if flags & MAP_SHARED == 0 || flags & MAP_ANONYMOUS != 0 {
        return fail(error::code::EINVAL);
    }
    if prot & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0 {
        return fail(error::code::EINVAL);
    }
    let page_size = MMAP_MIN_DEFAULT;
    if length == 0 || !length.is_multiple_of(page_size) {
        return fail(error::code::EINVAL);
    }
    if offset < 0 || !(offset as usize).is_multiple_of(page_size) {
        return fail(error::code::EINVAL);
    }
    let offset = offset as usize;
    let Some(last) = offset.checked_add(length) else {
        return fail(error::code::EINVAL);
    };
    if last > capacity {
        // Mapping past the object would hand the process frames that belong to
        // whatever buddy handed out next.
        return fail(error::code::EINVAL);
    }
    let Some(phys) = base.checked_add(offset) else {
        return fail(error::code::EINVAL);
    };

    let mut kflags = MemFlags::READ;
    if prot & PROT_WRITE != 0 {
        kflags |= MemFlags::WRITE;
    }
    if prot & PROT_EXEC != 0 {
        kflags |= MemFlags::EXECUTE;
    }

    let thread = scheduler::current_thread_ref();
    let Some(proc) = thread.process() else {
        return fail(error::code::EINVAL);
    };
    Some(place(
        proc.address_space(),
        addr,
        length,
        flags,
        page_size,
        "shared memory",
        |start, end| {
            proc.address_space()
                .reserve_device(start, end, kflags, phys)
                .map(|_| ())
        },
    ))
}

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
        .ioctl(
            libc::FBIOGET_FSCREENINFO as u32,
            &mut fixed as *mut _ as usize,
        )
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
    place(
        aspace,
        addr,
        length,
        flags,
        page_size,
        "framebuffer",
        |start, end| aspace.reserve_device(start, end, kflags, phys).map(|_| ()),
    )
}

/// Change the access permissions of the mapped range `[addr, addr + length)`
/// (`mprotect(2)`).
///
/// Returns `0` on success or a negative errno. `addr` and `length` must be
/// page-aligned multiples, the whole range must be covered by anonymous VMAs
/// and must not touch the user stack or a device mapping. Unknown `prot` bits
/// are rejected with `EINVAL`. `PROT_NONE` retracts the leaves to bare PFNs so
/// the frames and their contents survive for a later `mprotect` that restores
/// access; a fault on the range is delivered as `SIGSEGV`.
/// `PROT_WRITE`/`PROT_EXEC` imply `PROT_READ`, matching the hardware's WARL
/// behaviour.
#[cfg(not(all(paging, target_arch = "riscv64")))]
pub fn do_mprotect(_addr: usize, _length: usize, _prot: libc::c_int) -> libc::c_int {
    crate::error::code::ENOSYS.to_errno()
}

/// See the non-RV64 stub above for the contract; this is the real
/// implementation.
#[cfg(all(paging, target_arch = "riscv64"))]
pub fn do_mprotect(addr: usize, length: usize, prot: libc::c_int) -> libc::c_int {
    use crate::{error, mm::MemFlags, scheduler};

    let prot = prot as usize;
    const PROT_KNOWN: usize = PROT_NONE | PROT_READ | PROT_WRITE | PROT_EXEC;
    if prot & !PROT_KNOWN != 0 {
        return error::code::EINVAL.to_errno();
    }
    let mut kflags = MemFlags::empty();
    if prot & PROT_READ != 0 {
        kflags |= MemFlags::READ;
    }
    if prot & PROT_WRITE != 0 {
        kflags |= MemFlags::WRITE;
    }
    if prot & PROT_EXEC != 0 {
        kflags |= MemFlags::EXECUTE;
    }
    // Sv39 reserves W=1/R=0 and X=1/R=0; writable or executable mappings are
    // always readable too, as on Linux/RISC-V hardware.
    if kflags.intersects(MemFlags::WRITE | MemFlags::EXECUTE) {
        kflags |= MemFlags::READ;
    }
    let thread = scheduler::current_thread_ref();
    let Some(proc) = thread.process() else {
        return error::code::EINVAL.to_errno();
    };
    match proc.address_space().mprotect_range(addr, length, kflags) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

/// Release the mapped range `[addr, addr + length)` (`munmap(2)`).
///
/// Returns `0` on success or a negative errno. `addr` and `length` must be
/// page aligned and `length` must be non-zero. Anonymous pages return to the
/// buddy pool (a frame still shared through COW only loses one reference); a
/// device mapping (the framebuffer) loses its leaves and VMA but never its
/// frames. A range with no mapping at all is a successful no-op, matching
/// Linux; a range touching the kernel-managed user stack is refused with
/// `EPERM`.
#[cfg(not(all(paging, target_arch = "riscv64")))]
pub fn do_munmap(_addr: usize, _length: usize) -> libc::c_int {
    crate::error::code::ENOSYS.to_errno()
}

/// See the non-RV64 stub above for the contract; this is the real
/// implementation.
#[cfg(all(paging, target_arch = "riscv64"))]
pub fn do_munmap(addr: usize, length: usize) -> libc::c_int {
    use crate::{error, scheduler};

    if length == 0 {
        return error::code::EINVAL.to_errno();
    }
    let thread = scheduler::current_thread_ref();
    let Some(proc) = thread.process() else {
        return error::code::EINVAL.to_errno();
    };
    match proc.address_space().release_range(addr, length) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

/// Direct-call entry used by `bk_syscall!` in `syscall_mode = "dsc"` builds.
///
/// Kept next to `handle_context` so the two entry paths cannot drift: both end
/// in `do_mmap`, and the swi table reaches this one through the same argument
/// list the user ABI defines.
pub fn handle(
    addr: *mut core::ffi::c_void,
    length: usize,
    prot: libc::c_int,
    flags: libc::c_int,
    fd: libc::c_int,
    offset: libc::off_t,
) -> isize {
    do_mmap(
        addr as usize,
        length,
        prot as usize,
        flags as usize,
        fd,
        offset as isize,
    )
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
