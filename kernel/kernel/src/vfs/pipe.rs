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

//! Anonymous pipes (`pipe2(2)`): a bounded byte ring with one read end and
//! one write end, each a [`FileOps`] descriptor that shares the ring.
//!
//! Reads block until a byte arrives or every write end is closed (then EOF).
//! Writes block while the ring is full and fail with `EPIPE` once every read
//! end is closed. `O_NONBLOCK` turns both waits into `EAGAIN`. Blocking uses
//! `scheduler::yield_me()` polling, the same cooperative pattern the socket
//! and input paths use.

use crate::{
    error::{code, Error},
    scheduler,
    vfs::{
        file::{FileAttr, FileOps, OpenFlags, POLLERR, POLLHUP, POLLIN, POLLOUT},
        syscalls::current_fd,
        utils::SeekFrom,
    },
};
use alloc::{collections::VecDeque, sync::Arc};
use core::{
    ffi::c_int,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
};
use spin::Mutex;

/// Capacity of one pipe buffer, matching Linux's default pipe size.
pub const PIPE_CAPACITY: usize = 64 * 1024;

struct PipeState {
    buffer: VecDeque<u8>,
    /// Number of open descriptors at each end. A new pipe starts with one of
    /// each; `dup` adds to one side and closing the last descriptor of a side
    /// wakes the opposite end (EOF / `EPIPE`).
    readers: usize,
    writers: usize,
}

struct PipeInner {
    state: Mutex<PipeState>,
}

impl PipeInner {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(PipeState {
                buffer: VecDeque::new(),
                readers: 1,
                writers: 1,
            }),
        })
    }
}

/// One end of an anonymous pipe.
pub struct PipeEnd {
    inner: Arc<PipeInner>,
    write: bool,
    open_flags: AtomicI32,
    /// Ensures one descriptor decrements its end's reference count once even
    /// if a close path visits the same shared description twice.
    closed: AtomicBool,
}

impl PipeEnd {
    fn new(inner: Arc<PipeInner>, write: bool, flags: c_int) -> Arc<Self> {
        // The access mode is part of the open-file flags, like a `File`'s.
        let access = if write {
            libc::O_WRONLY
        } else {
            libc::O_RDONLY
        };
        Arc::new(Self {
            inner,
            write,
            open_flags: AtomicI32::new(access | flags),
            closed: AtomicBool::new(false),
        })
    }

    fn is_nonblock(&self) -> bool {
        self.flags().contains(OpenFlags::O_NONBLOCK)
    }

    fn release_end(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut state = self.inner.state.lock();
        if self.write {
            state.writers = state.writers.saturating_sub(1);
        } else {
            state.readers = state.readers.saturating_sub(1);
        }
    }
}

impl FileOps for PipeEnd {
    fn read(&self, buf: &mut [u8]) -> Result<usize, Error> {
        if self.write {
            return Err(code::EBADF);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut state = self.inner.state.lock();
            if !state.buffer.is_empty() {
                let n = buf.len().min(state.buffer.len());
                for slot in &mut buf[..n] {
                    if let Some(byte) = state.buffer.pop_front() {
                        *slot = byte;
                    }
                }
                return Ok(n);
            }
            // No writers left and the buffer drained: end of file.
            if state.writers == 0 {
                return Ok(0);
            }
            drop(state);
            if self.is_nonblock() {
                return Err(code::EAGAIN);
            }
            scheduler::yield_me();
        }
    }

    fn write(&self, buf: &[u8]) -> Result<usize, Error> {
        if !self.write {
            return Err(code::EBADF);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut state = self.inner.state.lock();
            if state.readers == 0 {
                return Err(code::EPIPE);
            }
            let free = PIPE_CAPACITY.saturating_sub(state.buffer.len());
            if free > 0 {
                let n = free.min(buf.len());
                state.buffer.extend(&buf[..n]);
                return Ok(n);
            }
            drop(state);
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
        let state = self.inner.state.lock();
        let mut ready = 0;
        if self.write {
            if events & POLLOUT != 0 && state.readers > 0 && state.buffer.len() < PIPE_CAPACITY {
                ready |= POLLOUT;
            }
            if state.readers == 0 {
                ready |= POLLERR;
            }
        } else {
            if events & POLLIN != 0 && !state.buffer.is_empty() {
                ready |= POLLIN;
            }
            if state.writers == 0 {
                ready |= POLLHUP;
            }
        }
        ready
    }

    fn close(&self) -> Result<(), Error> {
        self.release_end();
        Ok(())
    }

    fn resize(&self, _new_size: usize) -> Result<(), Error> {
        Err(code::EINVAL)
    }

    fn dup(&self, close_on_exec: bool) -> Result<Arc<dyn FileOps>, Error> {
        // `dup` keeps the same file offset/status flags but needs its own
        // close bookkeeping, so count one more descriptor for this end.
        {
            let mut state = self.inner.state.lock();
            if self.write {
                state.writers += 1;
            } else {
                state.readers += 1;
            }
        }
        let access = if self.write {
            libc::O_WRONLY
        } else {
            libc::O_RDONLY
        };
        let mut flags = self.flags();
        if close_on_exec {
            flags |= OpenFlags::O_CLOEXEC;
        }
        Ok(Arc::new(Self {
            inner: self.inner.clone(),
            write: self.write,
            open_flags: AtomicI32::new(access | flags.bits()),
            closed: AtomicBool::new(false),
        }))
    }

    fn stat(&self) -> FileAttr {
        FileAttr {
            mode: (crate::vfs::inode_mode::InodeFileType::Fifo as u32) | 0o600,
            nlinks: 1,
            blk_size: 4096,
            size: self.inner.state.lock().buffer.len(),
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

/// Build a pipe and install both of its descriptors, returning the pair in
/// `[read, write]` order.
///
/// The user-facing part — putting the numbers where the caller can read them —
/// belongs to the syscall entry, because only that layer knows whether the
/// caller's pointer is a user address. Kernel callers (the pipe unit test)
/// take the pair directly and never touch a user pointer.
pub fn alloc_pipe(flags: c_int) -> Result<[c_int; 2], Error> {
    if flags & !(libc::O_CLOEXEC | libc::O_NONBLOCK) != 0 {
        return Err(code::EINVAL);
    }
    let inner = PipeInner::new();
    let read_end = PipeEnd::new(inner.clone(), false, flags);
    let write_end = PipeEnd::new(inner, true, flags);
    current_fd!(mut fd_manager, err: Err(code::EMFILE));
    let read_fd = fd_manager.alloc_fd(read_end);
    let write_fd = fd_manager.alloc_fd(write_end);
    Ok([read_fd, write_fd])
}

/// Create a pipe and hand its read/write descriptors to the caller
/// (`pipe2(2)`): `fds[0]` is the read end, `fds[1]` the write end.
pub fn pipe2(fds: *mut c_int, flags: c_int) -> c_int {
    if fds.is_null() {
        return -libc::EFAULT;
    }
    if flags & !(libc::O_CLOEXEC | libc::O_NONBLOCK) != 0 {
        return -libc::EINVAL;
    }
    let pair = match alloc_pipe(flags) {
        Ok(pair) => pair,
        Err(err) => return err.to_errno(),
    };
    crate::vfs::syscalls::write_fd_pair(fds, pair)
}
