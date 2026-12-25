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

//! Connected `AF_UNIX` pairs (`socketpair(2)`).
//!
//! A pair is two descriptors holding opposite ends of one bidirectional byte
//! stream. Unlike a pipe, each descriptor reads *and* writes: what one end
//! writes the other end reads, in both directions, through two independent
//! bounded queues. That is the shape a Wayland connection has — a client and
//! a compositor exchange requests and events over one socket — so it is the
//! first piece of the socket layer the display path needs.
//!
//! Close semantics differ from a pipe as well. Closing one end makes the
//! other end's reads return EOF once its queue drains, and its writes fail
//! with `EPIPE`; the descriptor itself stays usable for the direction whose
//! peer is still there. Blocking follows the pipe's cooperative
//! `scheduler::yield_me()` pattern, and `O_NONBLOCK` turns both waits into
//! `EAGAIN`.
//!
//! Not here yet, and deliberately so: pathname binding (`bind`/`connect`),
//! `SCM_RIGHTS` credentials passing, `SOCK_SEQPACKET`/`SOCK_DGRAM` message
//! boundaries. `socketpair(2)` is the smallest complete socket two processes
//! can already talk through today.

use crate::{
    error::{code, Error},
    scheduler,
    vfs::{
        file::{FileAttr, FileOps, OpenFlags, POLLERR, POLLHUP, POLLIN, POLLOUT},
        syscalls::current_fd,
        utils::SeekFrom,
    },
};
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    ffi::c_int,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
};
use spin::Mutex;

/// Capacity of one direction, matching the pipe buffer.
pub const SOCKET_CAPACITY: usize = 64 * 1024;

/// Which half of the pair a descriptor is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    A,
    B,
}

/// One `SCM_RIGHTS` package travelling with the byte stream.
///
/// The descriptors are kernel objects (`Arc<dyn FileOps>`), not numbers: the
/// receiver installs them into whichever process is reading, so handing a
/// `memfd` across a process boundary does not depend on the two sides agreeing
/// on a number.
struct Control {
    fds: Vec<Arc<dyn FileOps>>,
}

struct SocketState {
    /// Bytes travelling `B` → `A`: what `A` reads.
    to_a: VecDeque<u8>,
    /// Bytes travelling `A` → `B`: what `B` reads.
    to_b: VecDeque<u8>,
    /// Number of open descriptors at each end. A new pair starts with one of
    /// each; `dup` adds to one side, and closing the last descriptor of a side
    /// wakes the opposite end (EOF / `EPIPE`).
    a_open: usize,
    b_open: usize,
    /// `SCM_RIGHTS` packages waiting to be picked up with the bytes they came
    /// with, one queue per direction like the bytes themselves.
    control_to_a: VecDeque<Control>,
    control_to_b: VecDeque<Control>,
}

struct SocketInner {
    state: Mutex<SocketState>,
}

impl SocketInner {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SocketState {
                to_a: VecDeque::new(),
                to_b: VecDeque::new(),
                a_open: 1,
                b_open: 1,
                control_to_a: VecDeque::new(),
                control_to_b: VecDeque::new(),
            }),
        })
    }
}

/// One end of a connected `AF_UNIX` pair.
pub struct UnixEnd {
    inner: Arc<SocketInner>,
    side: Side,
    open_flags: AtomicI32,
    /// Ensures one descriptor decrements its end's reference count once even
    /// if a close path visits the same shared description twice.
    closed: AtomicBool,
}

impl UnixEnd {
    fn new(inner: Arc<SocketInner>, side: Side, flags: c_int) -> Arc<Self> {
        // A socket descriptor is opened for both directions; the access mode
        // lives in the open-file flags exactly like a `File`'s.
        Arc::new(Self {
            inner,
            side,
            open_flags: AtomicI32::new(libc::O_RDWR | flags),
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
        match self.side {
            Side::A => state.a_open = state.a_open.saturating_sub(1),
            Side::B => state.b_open = state.b_open.saturating_sub(1),
        }
    }
}

impl FileOps for UnixEnd {
    fn read(&self, buf: &mut [u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut state = self.inner.state.lock();
            let peer_open = match self.side {
                Side::A => state.b_open,
                Side::B => state.a_open,
            };
            let inbox = match self.side {
                Side::A => &mut state.to_a,
                Side::B => &mut state.to_b,
            };
            if !inbox.is_empty() {
                let n = buf.len().min(inbox.len());
                for slot in &mut buf[..n] {
                    if let Some(byte) = inbox.pop_front() {
                        *slot = byte;
                    }
                }
                return Ok(n);
            }
            // The peer hung up and the queue drained: end of file.
            if peer_open == 0 {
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
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut state = self.inner.state.lock();
            let peer_open = match self.side {
                Side::A => state.b_open,
                Side::B => state.a_open,
            };
            if peer_open == 0 {
                return Err(code::EPIPE);
            }
            let outbox = match self.side {
                Side::A => &mut state.to_b,
                Side::B => &mut state.to_a,
            };
            let free = SOCKET_CAPACITY.saturating_sub(outbox.len());
            if free > 0 {
                let n = free.min(buf.len());
                outbox.extend(&buf[..n]);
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
        let (inbox_len, outbox_len, peer_open) = match self.side {
            Side::A => (state.to_a.len(), state.to_b.len(), state.b_open),
            Side::B => (state.to_b.len(), state.to_a.len(), state.a_open),
        };
        let mut ready = 0;
        if events & POLLIN != 0 && inbox_len > 0 {
            ready |= POLLIN;
        }
        if events & POLLOUT != 0 && peer_open > 0 && outbox_len < SOCKET_CAPACITY {
            ready |= POLLOUT;
        }
        if peer_open == 0 {
            // Writes fail and reads end here, and `poll` says so the same way
            // a peer close on a pipe does.
            ready |= POLLHUP | POLLERR;
        }
        ready
    }

    fn close(&self) -> Result<(), Error> {
        self.release_end();
        Ok(())
    }

    fn is_local_socket(&self) -> bool {
        true
    }

    fn send_with_control(
        &self,
        buf: &[u8],
        fds: Vec<Arc<dyn FileOps>>,
    ) -> Option<Result<usize, Error>> {
        Some((|| {
            // The bytes go first: a peer that has gone away has to fail this
            // call, and a queued descriptor nobody will read is a leak.
            let n = self.write(buf)?;
            if !fds.is_empty() {
                let mut state = self.inner.state.lock();
                let peer_queue = match self.side {
                    Side::A => &mut state.control_to_b,
                    Side::B => &mut state.control_to_a,
                };
                peer_queue.push_back(Control { fds });
            }
            Ok(n)
        })())
    }

    fn recv_with_control(
        &self,
        buf: &mut [u8],
    ) -> Option<Result<(usize, Vec<Arc<dyn FileOps>>), Error>> {
        Some((|| {
            let n = self.read(buf)?;
            // A package is delivered with the next successful read, which is
            // the message boundary the sender meant: one `sendmsg` with one
            // `SCM_RIGHTS` becomes one `recvmsg` carrying it.
            let fds = {
                let mut state = self.inner.state.lock();
                let queue = match self.side {
                    Side::A => &mut state.control_to_a,
                    Side::B => &mut state.control_to_b,
                };
                queue
                    .pop_front()
                    .map(|control| control.fds)
                    .unwrap_or_default()
            };
            Ok((n, fds))
        })())
    }

    fn resize(&self, _new_size: usize) -> Result<(), Error> {
        Err(code::EINVAL)
    }

    fn dup(&self, close_on_exec: bool) -> Result<Arc<dyn FileOps>, Error> {
        {
            let mut state = self.inner.state.lock();
            match self.side {
                Side::A => state.a_open += 1,
                Side::B => state.b_open += 1,
            }
        }
        let mut flags = self.flags();
        if close_on_exec {
            flags |= OpenFlags::O_CLOEXEC;
        }
        Ok(Arc::new(Self {
            inner: self.inner.clone(),
            side: self.side,
            open_flags: AtomicI32::new(libc::O_RDWR | flags.bits()),
            closed: AtomicBool::new(false),
        }))
    }

    fn stat(&self) -> FileAttr {
        FileAttr {
            mode: (crate::vfs::inode_mode::InodeFileType::Socket as u32) | 0o600,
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

/// Create a connected `AF_UNIX` pair and install both descriptors in the
/// caller's fd table (`socketpair(2)`).
///
/// `fds[0]` and `fds[1]` are the two ends; they are interchangeable, which is
/// what the standard requires for a socket pair.
pub fn socketpair(fds: *mut c_int, domain: c_int, type_: c_int, protocol: c_int) -> c_int {
    if fds.is_null() {
        return -libc::EFAULT;
    }
    if domain != libc::AF_UNIX {
        return -libc::EAFNOSUPPORT;
    }
    if protocol != 0 {
        return -libc::EPROTONOSUPPORT;
    }
    // `SOCK_CLOEXEC`/`SOCK_NONBLOCK` ride in the type word, below the base
    // type; the base type has to be a stream this layer can carry.
    const SOCK_TYPE_MASK: c_int = 0xf;
    let base = type_ & SOCK_TYPE_MASK;
    if base != libc::SOCK_STREAM {
        return -libc::EOPNOTSUPP;
    }
    if type_ & !(SOCK_TYPE_MASK | libc::O_NONBLOCK | libc::SOCK_CLOEXEC) != 0 {
        return -libc::EINVAL;
    }
    let mut flags = 0;
    // `SOCK_NONBLOCK` is `O_NONBLOCK` by definition on Linux, and this libc
    // only names the file-descriptor spelling.
    if type_ & libc::O_NONBLOCK != 0 {
        flags |= libc::O_NONBLOCK;
    }
    if type_ & libc::SOCK_CLOEXEC != 0 {
        flags |= libc::O_CLOEXEC;
    }

    let pair = match alloc_pair(flags) {
        Ok(pair) => pair,
        Err(err) => return err.to_errno(),
    };
    crate::vfs::syscalls::write_fd_pair(fds, pair)
}

/// Build a connected pair and install both descriptors, returning them in
/// `[A, B]` order. Kernel callers take the pair directly; the syscall entry
/// puts the numbers where the user can read them.
pub fn alloc_pair(flags: c_int) -> Result<[c_int; 2], Error> {
    let inner = SocketInner::new();
    let a = UnixEnd::new(inner.clone(), Side::A, flags);
    let b = UnixEnd::new(inner, Side::B, flags);
    current_fd!(mut fd_manager, err: Err(code::EMFILE));
    let fd_a = fd_manager.alloc_fd(a);
    let fd_b = fd_manager.alloc_fd(b);
    Ok([fd_a, fd_b])
}
