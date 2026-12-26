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

//! Counter objects for waking an event loop (`eventfd(2)`).
//!
//! An event loop has to be interruptible from outside the descriptors it is
//! already waiting on: a Wayland compositor blocking in `poll(2)` on its
//! listening socket has nothing to read when a client it already accepted
//! queues a request, and it cannot spin. Linux's answer is a descriptor that
//! is only a counter — anyone can `write(2)` 8 bytes into it and the poller
//! wakes up with `POLLIN`, then drains it with an 8-byte `read(2)`.
//!
//! Two details make it usable rather than merely present:
//!
//! * a read returns the whole counter and resets it to zero, so one wakeup
//!   covers every write that happened before it;
//! * with `EFD_SEMAPHORE` a read returns `1` and subtracts one instead, which
//!   is the counting form a work queue wants.
//!
//! A counter that would reach `u64::MAX` makes the writer wait instead of
//! wrapping, and `O_NONBLOCK` turns both waits into `EAGAIN`; the blocking is
//! the same cooperative `scheduler::yield_me()` polling the pipe and socket
//! paths use.

use crate::{
    error::{code, Error},
    scheduler,
    vfs::{
        file::{FileAttr, FileOps, OpenFlags, POLLIN, POLLOUT},
        syscalls::current_fd,
        utils::SeekFrom,
    },
};
use alloc::sync::Arc;
use core::{
    ffi::c_int,
    sync::atomic::{AtomicI32, Ordering},
};
use spin::Mutex;

/// `EFD_SEMAPHORE`: one count per read instead of a full drain.
const EFD_SEMAPHORE: c_int = 1;

/// `EFD_NONBLOCK` in the numbering an `rv64` caller uses.
///
/// This kernel resolves `libc` through its newlib module, where `O_NONBLOCK`
/// is `0o40000`; a caller built against the Linux numbers — which is what the
/// precompiled `std` and every program on the image do — passes `0o4000`. Both
/// bits mean "do not block", so both are recognised and the kernel's own bit is
/// what gets stored.
const O_NONBLOCK_CALLER: c_int = 0o4000;

/// A counter never reaches this value: `u64::MAX` is the "full" marker.
const COUNTER_MAX: u64 = u64::MAX;

/// One `eventfd` counter, shared by every descriptor that refers to it.
pub struct EventFdFile {
    /// Shared by every descriptor that refers to this object: `dup` must keep
    /// both descriptors counting the same wakes.
    counter: Arc<Mutex<u64>>,
    semaphore: bool,
    open_flags: AtomicI32,
}

impl EventFdFile {
    /// Create the object `eventfd(2)` returns.
    ///
    /// `init` is the starting count; `u32::MAX` is the one value Linux
    /// rejects, because it is the read that would never be able to report it.
    pub fn new_file(init: u32, flags: c_int) -> Result<Arc<dyn FileOps>, Error> {
        let nonblock = flags & (O_NONBLOCK_CALLER | libc::O_NONBLOCK) != 0;
        let known = O_NONBLOCK_CALLER | libc::O_NONBLOCK | libc::O_CLOEXEC | EFD_SEMAPHORE;
        if flags & !known != 0 {
            return Err(code::EINVAL);
        }
        if init == u32::MAX {
            return Err(code::EINVAL);
        }
        let mut file_flags = 0;
        if flags & libc::O_CLOEXEC != 0 {
            file_flags |= libc::O_CLOEXEC;
        }
        if nonblock {
            file_flags |= libc::O_NONBLOCK;
        }
        Ok(Arc::new(Self {
            counter: Arc::new(Mutex::new(init as u64)),
            semaphore: flags & EFD_SEMAPHORE != 0,
            open_flags: AtomicI32::new(libc::O_RDWR | file_flags),
        }))
    }

    fn is_nonblock(&self) -> bool {
        self.flags().contains(OpenFlags::O_NONBLOCK)
    }

    fn readable(&self) -> bool {
        *self.counter.lock() > 0
    }
}

impl FileOps for EventFdFile {
    fn read(&self, buf: &mut [u8]) -> Result<usize, Error> {
        // The value is one `uint64_t`; a shorter buffer is a programming
        // error, not a stream to be chunked.
        if buf.len() < core::mem::size_of::<u64>() {
            return Err(code::EINVAL);
        }
        loop {
            let mut counter = self.counter.lock();
            if *counter > 0 {
                let value = if self.semaphore {
                    *counter -= 1;
                    1
                } else {
                    let value = *counter;
                    *counter = 0;
                    value
                };
                drop(counter);
                buf[..core::mem::size_of::<u64>()].copy_from_slice(&value.to_ne_bytes());
                return Ok(core::mem::size_of::<u64>());
            }
            drop(counter);
            if self.is_nonblock() {
                return Err(code::EAGAIN);
            }
            scheduler::yield_me();
        }
    }

    fn write(&self, buf: &[u8]) -> Result<usize, Error> {
        if buf.len() < core::mem::size_of::<u64>() {
            return Err(code::EINVAL);
        }
        let value = u64::from_ne_bytes(buf[..core::mem::size_of::<u64>()].try_into().unwrap());
        // `u64::MAX` is the full marker; it cannot also be an increment.
        if value == COUNTER_MAX {
            return Err(code::EINVAL);
        }
        loop {
            let mut counter = self.counter.lock();
            if let Some(sum) = counter.checked_add(value)
                && sum < COUNTER_MAX
            {
                *counter = sum;
                return Ok(core::mem::size_of::<u64>());
            }
            drop(counter);
            if self.is_nonblock() {
                return Err(code::EAGAIN);
            }
            scheduler::yield_me();
        }
    }

    fn seek(&self, _seek_from: SeekFrom) -> Result<usize, Error> {
        Err(code::ESPIPE)
    }

    fn poll_ready(&self, events: i16) -> i16 {
        let count = *self.counter.lock();
        let mut ready = 0;
        if events & POLLIN != 0 && count > 0 {
            ready |= POLLIN;
        }
        // Writable until one more increment could reach the full marker.
        if events & POLLOUT != 0 && count < COUNTER_MAX - 1 {
            ready |= POLLOUT;
        }
        ready
    }

    fn resize(&self, _new_size: usize) -> Result<(), Error> {
        Err(code::EINVAL)
    }

    fn dup(&self, close_on_exec: bool) -> Result<Arc<dyn FileOps>, Error> {
        let mut flags = self.flags();
        if close_on_exec {
            flags |= OpenFlags::O_CLOEXEC;
        }
        Ok(Arc::new(Self {
            counter: self.counter.clone(),
            semaphore: self.semaphore,
            open_flags: AtomicI32::new(libc::O_RDWR | flags.bits()),
        }))
    }

    fn stat(&self) -> FileAttr {
        FileAttr {
            mode: (crate::vfs::inode_mode::InodeFileType::Regular as u32) | 0o600,
            nlinks: 1,
            blk_size: 4096,
            size: 0,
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

/// Create a counter and install its descriptor (`eventfd(2)`).
pub fn eventfd(init: u32, flags: c_int) -> Result<c_int, Error> {
    let file = EventFdFile::new_file(init, flags)?;
    current_fd!(mut fd_manager, err: Err(code::EMFILE));
    Ok(fd_manager.alloc_fd(file))
}
