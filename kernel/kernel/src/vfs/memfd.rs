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

//! Shared anonymous memory (`memfd_create(2)`).
//!
//! A `memfd` is the object two processes put pixels in when they are not the
//! same process: a Wayland client draws into a buffer it owns, hands the
//! descriptor over the socket, and the compositor reads the bytes out. That
//! requires memory that is (a) not private to either address space, and (b)
//! mappable by both, which is exactly what `MAP_SHARED` on a file means on
//! Linux.
//!
//! This kernel has no page cache, so the simplest object that keeps both
//! promises is one contiguous, zeroed run of frames taken from buddy at the
//! size the caller asks for. The run is physical memory, the descriptor's
//! reads and writes walk it through the direct map, and `MAP_SHARED` installs
//! leaves that point straight at it — the same mechanism the framebuffer
//! mapping uses, minus the device.
//!
//! Deliberately not here: growth beyond the reserved run (a `ftruncate` that
//! needs more memory reallocates the whole run), sealing (`MFD_ALLOW_SEALING`
//! is accepted and ignored), file paths (`/proc/<pid>/fd` does not exist), and
//! `SCM_RIGHTS` transfer across a socket. A process can open, size, map and
//! share the object; that is the part the display path needs first.

use crate::{
    allocator::frame::{alloc_pages_phys, free_pages_phys},
    error::{code, Error},
    vfs::{
        file::{FileAttr, FileOps, OpenFlags},
        inode_mode::InodeFileType,
        utils::SeekFrom,
    },
};
use alloc::sync::Arc;
use core::{
    ffi::{c_char, c_int},
    sync::atomic::{AtomicI32, AtomicUsize, Ordering},
};
use spin::Mutex;

/// Page size the run is measured in, matching the buddy allocator.
const PAGE_SIZE: usize = 4096;

/// A reserved run of frames and the length the caller asked for.
struct Pool {
    /// Physical base of the run, zero while nothing is reserved.
    phys: usize,
    /// How many bytes the run covers.
    capacity: usize,
}

impl Pool {
    const fn empty() -> Self {
        Self {
            phys: 0,
            capacity: 0,
        }
    }

    /// The bytes this pool actually holds, for the copy on a grow.
    fn size_or(&self, size: usize) -> usize {
        core::cmp::min(size, self.capacity)
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        if self.phys != 0 {
            // SAFETY: `phys` came from `alloc_pages_phys` and this is the only
            // owner; dropping the pool is the single release.
            unsafe { free_pages_phys(self.phys) };
        }
    }
}

/// The memory one `memfd` owns, shared by every descriptor that names it.
struct MemFdInner {
    pool: Mutex<Pool>,
    /// Logical size, set by `ftruncate`; may be smaller than the reservation.
    size: AtomicUsize,
}

impl MemFdInner {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pool: Mutex::new(Pool::empty()),
            size: AtomicUsize::new(0),
        })
    }

    /// Resize to `new_size`, reserving or releasing frames as needed.
    fn resize(&self, new_size: usize) -> Result<(), Error> {
        let mut pool = self.pool.lock();
        if new_size == 0 {
            *pool = Pool::empty();
            self.size.store(0, Ordering::Release);
            return Ok(());
        }
        if new_size > pool.capacity {
            // Buddy only hands out power-of-two runs, so a grow allocates the
            // rounded block and copies what the old one held.
            let pages = new_size.div_ceil(PAGE_SIZE);
            let Some(phys) = alloc_pages_phys(pages) else {
                return Err(code::ENOMEM);
            };
            let mut grown = Pool {
                phys,
                capacity: pages.next_power_of_two() * PAGE_SIZE,
            };
            if pool.phys != 0 {
                // SAFETY: both runs are owned by this pool and the copy stays
                // inside each one: the new run is strictly larger.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        pool.phys as *const u8,
                        grown.phys as *mut u8,
                        core::cmp::min(
                            pool.size_or(self.size.load(Ordering::Acquire)),
                            grown.capacity,
                        ),
                    );
                }
            }
            *pool = grown;
        }
        self.size.store(new_size, Ordering::Release);
        Ok(())
    }
}

/// One descriptor naming a shared memory object.
pub struct MemFdFile {
    inner: Arc<MemFdInner>,
    cursor: AtomicUsize,
    open_flags: AtomicI32,
}

impl MemFdFile {
    fn new(inner: Arc<MemFdInner>, flags: c_int) -> Arc<Self> {
        Arc::new(Self {
            inner,
            cursor: AtomicUsize::new(0),
            open_flags: AtomicI32::new(flags),
        })
    }

    /// The reserved run, for a read or write that starts at `offset`.
    fn run(&self, offset: usize, len: usize) -> Result<usize, Error> {
        let pool = self.inner.pool.lock();
        let end = offset.checked_add(len).ok_or(code::EINVAL)?;
        if pool.phys == 0 || end > pool.capacity {
            return Err(code::EFAULT);
        }
        Ok(pool.phys)
    }
}

impl FileOps for MemFdFile {
    fn read(&self, buf: &mut [u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        let cursor = self.cursor.load(Ordering::Acquire);
        let size = self.inner.size.load(Ordering::Acquire);
        if cursor >= size {
            return Ok(0);
        }
        let len = core::cmp::min(buf.len(), size - cursor);
        let phys = self.run(cursor, len)?;
        // SAFETY: the run is this object's memory and `len` stays inside it;
        // M-mode addresses are identity mapped, so the physical base is
        // readable directly.
        unsafe {
            core::ptr::copy_nonoverlapping(phys as *const u8, buf.as_mut_ptr(), len);
        }
        self.cursor.store(cursor + len, Ordering::Release);
        Ok(len)
    }

    fn write(&self, buf: &[u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        let cursor = self.cursor.load(Ordering::Acquire);
        let size = self.inner.size.load(Ordering::Acquire);
        if cursor >= size {
            // Past the logical end there is only the reservation to grow into;
            // a write that needs more than that has nowhere to go.
            return Err(code::ENOSPC);
        }
        let len = core::cmp::min(buf.len(), size - cursor);
        let phys = self.run(cursor, len)?;
        // SAFETY: as in `read`; `len` stays inside the run.
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), phys as *mut u8, len);
        }
        self.cursor.store(cursor + len, Ordering::Release);
        Ok(len)
    }

    /// Positional read (`pread(2)`): the bytes at `offset`, leaving the shared
    /// cursor alone so two readers of one pool do not fight over it.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        let size = self.inner.size.load(Ordering::Acquire);
        let at = offset as usize;
        if at >= size {
            return Ok(0);
        }
        let len = core::cmp::min(buf.len(), size - at);
        let phys = self.run(at, len)?;
        // SAFETY: the run is this object's memory and `len` stays inside it.
        unsafe {
            core::ptr::copy_nonoverlapping(phys as *const u8, buf.as_mut_ptr(), len);
        }
        Ok(len)
    }

    /// Positional write (`pwrite(2)`): writes at `offset` without moving the
    /// shared cursor. Past the logical end there is only the reservation.
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        let size = self.inner.size.load(Ordering::Acquire);
        let at = offset as usize;
        if at >= size {
            return Err(code::ENOSPC);
        }
        let len = core::cmp::min(buf.len(), size - at);
        let phys = self.run(at, len)?;
        // SAFETY: as in `read_at`; `len` stays inside the run.
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), phys as *mut u8, len);
        }
        Ok(len)
    }

    fn seek(&self, seek_from: SeekFrom) -> Result<usize, Error> {
        let size = self.inner.size.load(Ordering::Acquire);
        let cursor = self.cursor.load(Ordering::Acquire);
        let next = match seek_from {
            SeekFrom::Start(offset) => offset as i64,
            SeekFrom::Current(delta) => cursor as i64 + delta,
            SeekFrom::End(delta) => size as i64 + delta,
        };
        if next < 0 {
            return Err(code::EINVAL);
        }
        let next = next as usize;
        self.cursor.store(next, Ordering::Release);
        Ok(next)
    }

    fn resize(&self, new_size: usize) -> Result<(), Error> {
        self.inner.resize(new_size)
    }

    fn shared_region(&self) -> Option<(usize, usize)> {
        let pool = self.inner.pool.lock();
        let size = self.inner.size.load(Ordering::Acquire);
        if pool.phys == 0 {
            return None;
        }
        Some((pool.phys, core::cmp::min(size, pool.capacity)))
    }

    fn close(&self) -> Result<(), Error> {
        // Every descriptor holds an `Arc`; the last one dropping frees the run.
        Ok(())
    }

    fn dup(&self, close_on_exec: bool) -> Result<Arc<dyn FileOps>, Error> {
        let mut flags = self.flags();
        if close_on_exec {
            flags |= OpenFlags::O_CLOEXEC;
        }
        Ok(Arc::new(Self {
            inner: self.inner.clone(),
            cursor: AtomicUsize::new(self.cursor.load(Ordering::Acquire)),
            open_flags: AtomicI32::new(flags.bits()),
        }))
    }

    fn stat(&self) -> FileAttr {
        FileAttr {
            mode: (InodeFileType::Regular as u32) | 0o600,
            nlinks: 1,
            blk_size: PAGE_SIZE,
            size: self.inner.size.load(Ordering::Acquire),
            ..Default::default()
        }
    }

    fn flags(&self) -> OpenFlags {
        OpenFlags::from_bits_truncate(self.open_flags.load(Ordering::Relaxed))
    }

    fn set_flags(&self, flags: OpenFlags) {
        let access = self.open_flags.load(Ordering::Relaxed) & libc::O_ACCMODE;
        self.open_flags
            .store(access | flags.bits(), Ordering::Relaxed);
    }
}

/// Create a shared memory object and install its descriptor (`memfd_create`).
///
/// The object starts empty; `ftruncate` is what gives it bytes. That is the
/// order a Wayland client uses too — create, size, map, draw.
pub fn memfd_create(name: *const c_char, flags: c_int) -> c_int {
    /// `MFD_CLOEXEC`: the descriptor does not survive `execve`.
    const MFD_CLOEXEC: c_int = 0x0001;
    /// `MFD_ALLOW_SEALING`: accepted because refusing it would turn a portable
    /// program away, and ignored because this object has no seals to offer.
    const MFD_ALLOW_SEALING: c_int = 0x0002;
    const MFD_KNOWN: c_int = MFD_CLOEXEC | MFD_ALLOW_SEALING;

    if flags & !MFD_KNOWN != 0 {
        return -libc::EINVAL;
    }
    // The name is only a label on Linux — it shows up under `/proc` — and this
    // kernel has no such directory, so it is validated and dropped.
    if name.is_null() {
        return -libc::EFAULT;
    }

    let mut open_flags = libc::O_RDWR;
    if flags & MFD_CLOEXEC != 0 {
        open_flags |= libc::O_CLOEXEC;
    }
    let file = MemFdFile::new(MemFdInner::new(), open_flags);
    crate::vfs::syscalls::current_fd!(mut fd_manager, err: -libc::EMFILE);
    fd_manager.alloc_fd(file)
}
