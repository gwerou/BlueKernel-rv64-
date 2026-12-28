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

//! `AF_UNIX` sockets: connected pairs and named endpoints.
//!
//! A pair is two descriptors holding opposite ends of one bidirectional byte
//! stream. Unlike a pipe, each descriptor reads *and* writes: what one end
//! writes the other end reads, in both directions, through two independent
//! bounded queues. That is the shape a Wayland connection has — a client and
//! a compositor exchange requests and events over one socket — so it was the
//! first piece of the socket layer the display path needed.
//!
//! The second piece is the name. A Wayland client is not handed a pair; it
//! calls `connect(2)` on `$XDG_RUNTIME_DIR/wayland-0`, a path the compositor
//! published with `bind(2)` and `listen(2)`. So a descriptor here is either
//! *unbound*, *listening on a name*, or *connected* to a peer inside
//! [`SocketInner`], and the name space lives in the kernel rather than in a
//! filesystem: `bind` records the string and `connect` looks it up, so the
//! file itself never has to exist. A compositor can bind before its runtime
//! directory is populated, and nothing has to be unlinked on exit.
//!
//! Close semantics differ from a pipe as well. Closing one end makes the
//! other end's reads return EOF once its queue drains, and its writes fail
//! with `EPIPE`; the descriptor itself stays usable for the direction whose
//! peer is still there. `shutdown(2)` moves the same two markers without
//! giving up the descriptor, which is how a Wayland connection ends politely.
//! Blocking follows the pipe's cooperative `scheduler::yield_me()` pattern,
//! and `O_NONBLOCK` turns those waits into `EAGAIN`.
//!
//! Not here yet, and deliberately so: the abstract name space (`sun_path[0]`
//! == NUL), `SOCK_SEQPACKET`/`SOCK_DGRAM` message boundaries, and peer
//! credentials.

use crate::{
    error::{code, Error},
    scheduler,
    vfs::{
        file::{
            ControlRecv, ControlSend, FdPackage, FileAttr, FileOps, OpenFlags, POLLERR, POLLHUP,
            POLLIN, POLLOUT,
        },
        syscalls::current_fd,
        utils::SeekFrom,
    },
};
use alloc::{
    collections::{BTreeMap, VecDeque},
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::{
    ffi::c_int,
    sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering},
};
use spin::Mutex;

/// Capacity of one direction, matching the pipe buffer.
pub const SOCKET_CAPACITY: usize = 64 * 1024;

/// Longest name a `sockaddr_un` can carry, matching Linux's `sun_path` minus
/// its terminator.
pub const UNIX_PATH_MAX: usize = 107;

/// Backlog a listener starts with before `listen(2)` picks one.
const DEFAULT_BACKLOG: usize = 128;

/// `shutdown(2)` markers, one bit per direction.
const SHUT_READ: u8 = 1;
const SHUT_WRITE: u8 = 2;

/// Names published by `bind(2)`, keyed by path.
///
/// A kernel-side table keeps the display path independent of whether the
/// runtime directory exists yet and of what filesystem is mounted there; it
/// also means a compositor never has to unlink a stale socket file.
static PATHS: Mutex<BTreeMap<String, Arc<PathListener>>> = Mutex::new(BTreeMap::new());

/// Which half of a connection a descriptor is.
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
    /// Bytes already queued for the receiver when this message was sent, so a
    /// read can stop where the message starts.
    prefix: usize,
    /// Bytes this message carries: the receiver reads at most this many with
    /// the descriptors below.
    len: usize,
    fds: Vec<Arc<dyn FileOps>>,
}

struct SocketState {
    /// Bytes travelling `B` → `A`: what `A` reads.
    to_a: VecDeque<u8>,
    /// Bytes travelling `A` → `B`: what `B` reads.
    to_b: VecDeque<u8>,
    /// Number of open descriptors at each end. A new connection starts with
    /// one of each; `dup` adds to one side, and closing the last descriptor of
    /// a side wakes the opposite end (EOF / `EPIPE`).
    a_open: usize,
    b_open: usize,
    /// `SCM_RIGHTS` packages waiting to be picked up with the bytes they came
    /// with, one queue per direction like the bytes themselves.
    control_to_a: VecDeque<Control>,
    control_to_b: VecDeque<Control>,
    /// `SHUT_RD`/`SHUT_WR` asked for on each end. A read on a half that asked
    /// for `SHUT_RD` reports EOF; a write toward a peer that shut its read half
    /// fails with `EPIPE`, the same as a closed peer.
    a_shutdown: u8,
    b_shutdown: u8,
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
                a_shutdown: 0,
                b_shutdown: 0,
            }),
        })
    }

    /// Retire one end without a descriptor: used when a listener that never
    /// accepted a queued connection goes away.
    fn drop_side(&self, side: Side) {
        let mut state = self.state.lock();
        match side {
            Side::A => state.a_open = state.a_open.saturating_sub(1),
            Side::B => state.b_open = state.b_open.saturating_sub(1),
        }
    }

    /// Move one direction's `shutdown(2)` marker.
    fn shutdown(&self, side: Side, how: c_int) -> Result<(), Error> {
        let bits = match how {
            0 => SHUT_READ,
            1 => SHUT_WRITE,
            2 => SHUT_READ | SHUT_WRITE,
            _ => return Err(code::EINVAL),
        };
        let mut state = self.state.lock();
        match side {
            Side::A => state.a_shutdown |= bits,
            Side::B => state.b_shutdown |= bits,
        }
        Ok(())
    }
}

/// One end of a connected `AF_UNIX` stream.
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
        self.inner.drop_side(self.side);
    }

    /// Move bytes into `buf` and pull every queued message the same number of
    /// bytes closer to the front.
    ///
    /// `prefix` is a count of bytes still between the reader and that message,
    /// so it has to shrink by exactly what just left; a caller that owns the
    /// descriptor bookkeeping (the `recvmsg` path) uses this instead of `read`.
    fn take(&self, buf: &mut [u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut state = self.inner.state.lock();
            let (own_shutdown, peer_shutdown, peer_open) = match self.side {
                Side::A => (state.a_shutdown, state.b_shutdown, state.b_open),
                Side::B => (state.b_shutdown, state.a_shutdown, state.a_open),
            };
            if own_shutdown & SHUT_READ != 0 {
                return Ok(0);
            }
            let n = {
                let inbox = match self.side {
                    Side::A => &mut state.to_a,
                    Side::B => &mut state.to_b,
                };
                if inbox.is_empty() {
                    0
                } else {
                    let n = buf.len().min(inbox.len());
                    for slot in &mut buf[..n] {
                        if let Some(byte) = inbox.pop_front() {
                            *slot = byte;
                        }
                    }
                    n
                }
            };
            if n > 0 {
                let controls = match self.side {
                    Side::A => &mut state.control_to_a,
                    Side::B => &mut state.control_to_b,
                };
                for control in controls.iter_mut() {
                    control.prefix = control.prefix.saturating_sub(n);
                }
                return Ok(n);
            }
            // The peer hung up and the queue drained: end of file.
            if peer_open == 0 || peer_shutdown & SHUT_WRITE != 0 {
                return Ok(0);
            }
            drop(state);
            if self.is_nonblock() {
                return Err(code::EAGAIN);
            }
            scheduler::yield_me();
        }
    }
}

impl FileOps for UnixEnd {
    fn read(&self, buf: &mut [u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        // A message that carries descriptors is only whole at its first byte,
        // so a plain `read` stops in front of one: handing out those bytes
        // would drop the descriptors with them. A reader that asked for bytes
        // anyway takes the message and its descriptors are dropped with it, as
        // Linux closes descriptors its reader never received.
        let limit = {
            let mut state = self.inner.state.lock();
            let controls = match self.side {
                Side::A => &mut state.control_to_a,
                Side::B => &mut state.control_to_b,
            };
            match controls.front() {
                None => 0,
                Some(control) if control.prefix > 0 => control.prefix,
                Some(control) => {
                    let len = control.len;
                    controls.pop_front();
                    len
                }
            }
        };
        if limit == 0 {
            return self.take(buf);
        }
        let want = buf.len().min(limit);
        self.take(&mut buf[..want])
    }
    fn write(&self, buf: &[u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut state = self.inner.state.lock();
            let (own_shutdown, peer_shutdown, peer_open) = match self.side {
                Side::A => (state.a_shutdown, state.b_shutdown, state.b_open),
                Side::B => (state.b_shutdown, state.a_shutdown, state.a_open),
            };
            if own_shutdown & SHUT_WRITE != 0 || peer_open == 0 || peer_shutdown & SHUT_READ != 0 {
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
        let (inbox_len, outbox_len, peer_open, peer_shutdown, own_shutdown) = match self.side {
            Side::A => (
                state.to_a.len(),
                state.to_b.len(),
                state.b_open,
                state.b_shutdown,
                state.a_shutdown,
            ),
            Side::B => (
                state.to_b.len(),
                state.to_a.len(),
                state.a_open,
                state.a_shutdown,
                state.b_shutdown,
            ),
        };
        let mut ready = 0;
        // A read that would return 0 immediately counts as ready: bytes are
        // waiting, the peer stopped writing, or this half shut its read side.
        if events & POLLIN != 0
            && (inbox_len > 0
                || peer_open == 0
                || peer_shutdown & SHUT_WRITE != 0
                || own_shutdown & SHUT_READ != 0)
        {
            ready |= POLLIN;
        }
        if events & POLLOUT != 0
            && peer_open > 0
            && peer_shutdown & SHUT_READ == 0
            && own_shutdown & SHUT_WRITE == 0
            && outbox_len < SOCKET_CAPACITY
        {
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

    fn shutdown(&self, how: c_int) -> Result<(), Error> {
        self.inner.shutdown(self.side, how)
    }

    fn send_with_control(&self, buf: &[u8], fds: FdPackage) -> Option<ControlSend> {
        Some((|| {
            // The package is queued before the bytes are published, and it
            // records where its message starts and how long it is: a receiver
            // blocked in `read` wakes the moment the write lands, and must find
            // the descriptors paired with the message they came with, not with
            // whatever the queue happened to hold.
            let mut state = self.inner.state.lock();
            let nfds = fds.len();
            let peer_len = match self.side {
                Side::A => state.to_b.len(),
                Side::B => state.to_a.len(),
            };
            {
                let peer_queue = match self.side {
                    Side::A => &mut state.control_to_b,
                    Side::B => &mut state.control_to_a,
                };
                peer_queue.push_back(Control {
                    prefix: peer_len,
                    len: buf.len(),
                    fds,
                });
            }
            drop(state);
            let n = match self.write(buf) {
                Ok(n) => n,
                Err(error) => {
                    // Nothing was delivered, so nothing pairs with the package:
                    // take it back rather than leave a descriptor waiting for a
                    // message that will never come. A failed write has already
                    // broken the connection, so this is the only writer.
                    let mut state = self.inner.state.lock();
                    let peer_queue = match self.side {
                        Side::A => &mut state.control_to_b,
                        Side::B => &mut state.control_to_a,
                    };
                    peer_queue.pop_back();
                    return Err(error);
                }
            };
            Ok(n)
        })())
    }

    fn recv_with_control(&self, buf: &mut [u8], dontwait: bool) -> Option<ControlRecv> {
        Some((|| loop {
            // Descriptors belong to one message and one message only. The
            // queue entry says where its message starts and how long it is, so
            // a `recvmsg` takes exactly those bytes with exactly those
            // descriptors, and a message that arrived while another was still
            // queued cannot hand its descriptors to the wrong reader.
            let mut state = self.inner.state.lock();
            let inbox_len = match self.side {
                Side::A => state.to_a.len(),
                Side::B => state.to_b.len(),
            };
            let (prefix, len) = match self.side {
                Side::A => state
                    .control_to_a
                    .front()
                    .map_or((usize::MAX, 0), |control| (control.prefix, control.len)),
                Side::B => state
                    .control_to_b
                    .front()
                    .map_or((usize::MAX, 0), |control| (control.prefix, control.len)),
            };
            let (peer_open, peer_shutdown, own_shutdown) = match self.side {
                Side::A => (state.b_open, state.b_shutdown, state.a_shutdown),
                Side::B => (state.a_open, state.a_shutdown, state.b_shutdown),
            };
            if own_shutdown & SHUT_READ != 0 {
                return Ok((0, FdPackage::new()));
            }
            if inbox_len == 0 {
                // Nothing has arrived yet, so there is no telling whether the
                // bytes that will arrive start a message or continue one. Wait
                // for them, then decide: a `recvmsg` that ran ahead here would
                // take a message's bytes without its descriptors and leave the
                // entry behind to pair with somebody else's message.
                if peer_open == 0 || peer_shutdown & SHUT_WRITE != 0 {
                    // The wait above is also where the end of the stream is
                    // noticed: a peer that shut down or went away with nothing
                    // queued is an `EOF`, not an empty queue to spin on.
                    return Ok((0, FdPackage::new()));
                }
                drop(state);
                if self.is_nonblock() || dontwait {
                    return Err(code::EAGAIN);
                }
                scheduler::yield_me();
                continue;
            }
            if prefix > 0 || prefix == usize::MAX {
                // Nothing queued, bytes in front of the next message, or no
                // message at all: the plain read decides what is available.
                let room = if prefix == usize::MAX {
                    usize::MAX
                } else {
                    prefix
                };
                let want = buf.len().min(inbox_len).min(room.max(1));
                if want == 0 {
                    drop(state);
                    let n = self.take(buf)?;
                    return Ok((n, FdPackage::new()));
                }
                drop(state);
                let n = self.take(&mut buf[..want])?;
                return Ok((n, FdPackage::new()));
            }
            let want = buf.len().min(inbox_len).min(len);
            // The descriptors go with the first piece of their message: a
            // caller whose buffer is too small for the whole message still
            // learns which descriptor came, and the bytes left over arrive
            // without one, the way a truncated `recvmsg` behaves on Linux.
            let control = match self.side {
                Side::A => state.control_to_a.pop_front(),
                Side::B => state.control_to_b.pop_front(),
            };
            let fds = control.map(|control| control.fds).unwrap_or_default();
            drop(state);
            if want == 0 {
                return Ok((0, fds));
            }
            let n = self.take(&mut buf[..want])?;
            if n == 0 {
                return Ok((0, FdPackage::new()));
            }
            return Ok((n, fds));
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
        socket_attr()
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

fn socket_attr() -> FileAttr {
    FileAttr {
        mode: (crate::vfs::inode_mode::InodeFileType::Socket as u32) | 0o600,
        nlinks: 1,
        blk_size: 4096,
        size: 0,
        ..Default::default()
    }
}

/// The queue of connections waiting under one published name.
struct PathListener {
    path: String,
    /// Far ends of connections whose client has already returned from
    /// `connect(2)`, waiting for `accept(2)`.
    pending: Mutex<VecDeque<Arc<SocketInner>>>,
    capacity: AtomicUsize,
    /// Cleared when the listening descriptor closes: `connect` then refuses
    /// and a blocked `accept` gives up instead of waiting forever.
    live: AtomicBool,
}

impl PathListener {
    fn new(path: String) -> Self {
        Self {
            path,
            pending: Mutex::new(VecDeque::new()),
            capacity: AtomicUsize::new(DEFAULT_BACKLOG),
            live: AtomicBool::new(true),
        }
    }

    /// Hand the far end of a new connection to a waiting `accept`.
    fn push(&self, inner: Arc<SocketInner>, nonblock: bool) -> Result<(), Error> {
        loop {
            if !self.live.load(Ordering::Acquire) {
                return Err(code::ECONNREFUSED);
            }
            {
                let mut pending = self.pending.lock();
                if pending.len() < self.capacity.load(Ordering::Relaxed) {
                    pending.push_back(inner);
                    return Ok(());
                }
            }
            if nonblock {
                return Err(code::EAGAIN);
            }
            scheduler::yield_me();
        }
    }

    /// Take the next connection, waiting for one when the socket is blocking.
    fn pop(&self, nonblock: bool) -> Result<Arc<SocketInner>, Error> {
        loop {
            {
                let mut pending = self.pending.lock();
                if let Some(inner) = pending.pop_front() {
                    return Ok(inner);
                }
            }
            if !self.live.load(Ordering::Acquire) {
                return Err(code::EINVAL);
            }
            if nonblock {
                return Err(code::EAGAIN);
            }
            scheduler::yield_me();
        }
    }

    fn has_waiting(&self) -> bool {
        !self.pending.lock().is_empty()
    }

    /// Withdraw the name and refuse everyone still queued.
    fn close(&self) {
        self.live.store(false, Ordering::Release);
        {
            let mut names = PATHS.lock();
            // Only the listener the table still points at owns the name: a
            // newer `bind` may already have replaced an older one.
            let ours = names
                .get(&self.path)
                .is_some_and(|current| core::ptr::eq(Arc::as_ptr(current), self));
            if ours {
                names.remove(&self.path);
            }
        }
        let waiting: Vec<Arc<SocketInner>> = {
            let mut pending = self.pending.lock();
            pending.drain(..).collect()
        };
        for inner in waiting {
            // Nobody will ever accept these, so the server end is gone.
            inner.drop_side(Side::B);
        }
    }
}

/// What a named socket descriptor is doing right now.
enum Role {
    /// `socket(2)` returned it and `bind(2)` has not named it yet.
    Unbound,
    /// `bind(2)` published a name; `accept(2)` draws from the queue.
    Listening(Arc<PathListener>),
    /// A peer is on the other end and bytes move both ways.
    Connected(Arc<UnixEnd>),
}

struct Shared {
    role: Mutex<Role>,
    /// Descriptors sharing this open file description. `close` tears down only
    /// when the last one goes, like every other driver here.
    refs: AtomicUsize,
}

/// A named `AF_UNIX` socket: the descriptor a compositor binds and a client
/// connects to.
pub struct UnixSocketFile {
    shared: Arc<Shared>,
    open_flags: AtomicI32,
    /// How this socket's owner spells the `sockaddr_un` header (see
    /// [`FileOps::bind_path`]).
    short_header: AtomicBool,
}

impl UnixSocketFile {
    /// Create the object `socket(AF_UNIX, SOCK_STREAM, 0)` returns.
    ///
    /// The type word carries `SOCK_CLOEXEC`/`SOCK_NONBLOCK` below the base
    /// type, exactly as `socketpair(2)` reads it.
    pub fn new_file(type_: c_int, protocol: c_int) -> Result<Arc<dyn FileOps>, Error> {
        const SOCK_TYPE_MASK: c_int = 0xf;
        if protocol != 0 {
            return Err(code::ENOTSUP);
        }
        if type_ & SOCK_TYPE_MASK != libc::SOCK_STREAM {
            return Err(code::ENOTSUP);
        }
        if type_ & !(SOCK_TYPE_MASK | libc::O_NONBLOCK | libc::SOCK_CLOEXEC) != 0 {
            return Err(code::EINVAL);
        }
        let mut flags = 0;
        if type_ & libc::O_NONBLOCK != 0 {
            flags |= libc::O_NONBLOCK;
        }
        if type_ & libc::SOCK_CLOEXEC != 0 {
            flags |= libc::O_CLOEXEC;
        }
        Ok(Arc::new(Self {
            shared: Arc::new(Shared {
                role: Mutex::new(Role::Unbound),
                refs: AtomicUsize::new(1),
            }),
            open_flags: AtomicI32::new(libc::O_RDWR | flags),
            short_header: AtomicBool::new(false),
        }))
    }

    /// Wrap an already connected end, for the descriptor `accept(2)` returns.
    fn from_end(end: Arc<UnixEnd>) -> Arc<dyn FileOps> {
        Arc::new(Self {
            shared: Arc::new(Shared {
                role: Mutex::new(Role::Connected(end)),
                refs: AtomicUsize::new(1),
            }),
            open_flags: AtomicI32::new(libc::O_RDWR),
            short_header: AtomicBool::new(false),
        })
    }

    fn is_nonblock(&self) -> bool {
        self.flags().contains(OpenFlags::O_NONBLOCK)
    }

    /// The peer, when this descriptor is connected.
    fn connected(&self) -> Option<Arc<UnixEnd>> {
        let role = self.shared.role.lock();
        match &*role {
            Role::Connected(end) => Some(end.clone()),
            _ => None,
        }
    }

    /// `bind(2)`: publish `path` in the kernel name space.
    fn bind(&self, path: &str, short_header: bool) -> Result<(), Error> {
        self.short_header.store(short_header, Ordering::Relaxed);
        if path.is_empty() {
            return Err(code::EINVAL);
        }
        if path.len() > UNIX_PATH_MAX {
            return Err(code::ENAMETOOLONG);
        }
        let mut role = self.shared.role.lock();
        if !matches!(*role, Role::Unbound) {
            return Err(code::EINVAL);
        }
        let mut names = PATHS.lock();
        if names.contains_key(path) {
            return Err(code::EADDRINUSE);
        }
        let listener = Arc::new(PathListener::new(path.to_string()));
        names.insert(path.to_string(), listener.clone());
        *role = Role::Listening(listener);
        Ok(())
    }

    /// `listen(2)`: fix the backlog of a bound socket.
    fn listen(&self, backlog: c_int) -> Result<(), Error> {
        let role = self.shared.role.lock();
        match &*role {
            Role::Listening(listener) => {
                // A zero or negative backlog still accepts one connection, as
                // Linux does.
                listener
                    .capacity
                    .store(backlog.max(1) as usize, Ordering::Relaxed);
                Ok(())
            }
            _ => Err(code::EINVAL),
        }
    }

    /// `accept(2)`: take the next connection and give it its own descriptor.
    fn accept(&self) -> Result<Arc<dyn FileOps>, Error> {
        let listener = {
            let role = self.shared.role.lock();
            match &*role {
                Role::Listening(listener) => listener.clone(),
                _ => return Err(code::EINVAL),
            }
        };
        let inner = listener.pop(self.is_nonblock())?;
        // `accept(2)` does not carry the listener's `O_NONBLOCK` or
        // `O_CLOEXEC`; Linux hands back a plain blocking descriptor.
        let end = UnixEnd::new(inner, Side::B, 0);
        Ok(Self::from_end(end))
    }

    /// `connect(2)`: join the queue under `path`.
    fn connect(&self, path: &str, short_header: bool) -> Result<(), Error> {
        self.short_header.store(short_header, Ordering::Relaxed);
        {
            let role = self.shared.role.lock();
            if !matches!(*role, Role::Unbound) {
                return Err(code::EISCONN);
            }
        }
        let listener = PATHS.lock().get(path).cloned();
        let Some(listener) = listener else {
            return Err(code::ECONNREFUSED);
        };
        let inner = SocketInner::new();
        listener.push(inner.clone(), self.is_nonblock())?;
        let end = UnixEnd::new(inner, Side::A, 0);
        let mut role = self.shared.role.lock();
        *role = Role::Connected(end);
        Ok(())
    }
}

impl FileOps for UnixSocketFile {
    fn read(&self, buf: &mut [u8]) -> Result<usize, Error> {
        match self.connected() {
            Some(end) => end.read(buf),
            None => Err(code::ENOTCONN),
        }
    }

    fn write(&self, buf: &[u8]) -> Result<usize, Error> {
        match self.connected() {
            Some(end) => end.write(buf),
            None => Err(code::ENOTCONN),
        }
    }

    fn seek(&self, _seek_from: SeekFrom) -> Result<usize, Error> {
        Err(code::ESPIPE)
    }

    fn poll_ready(&self, events: i16) -> i16 {
        if let Some(end) = self.connected() {
            return end.poll_ready(events);
        }
        let role = self.shared.role.lock();
        if let Role::Listening(listener) = &*role {
            // A listener is readable when a connection is already waiting.
            return if listener.has_waiting() && events & POLLIN != 0 {
                POLLIN
            } else {
                0
            };
        }
        0
    }

    fn close(&self) -> Result<(), Error> {
        if self.shared.refs.fetch_sub(1, Ordering::AcqRel) != 1 {
            return Ok(());
        }
        let role = core::mem::replace(&mut *self.shared.role.lock(), Role::Unbound);
        match role {
            Role::Listening(listener) => listener.close(),
            Role::Connected(end) => end.release_end(),
            Role::Unbound => {}
        }
        Ok(())
    }

    fn is_local_socket(&self) -> bool {
        true
    }

    fn is_unix_socket(&self) -> bool {
        true
    }

    fn bind_path(&self, path: &str, short_header: bool) -> Result<(), Error> {
        self.bind(path, short_header)
    }

    fn connect_path(&self, path: &str, short_header: bool) -> Result<(), Error> {
        self.connect(path, short_header)
    }

    fn short_sockaddr_header(&self) -> bool {
        self.short_header.load(Ordering::Relaxed)
    }

    fn listen_on(&self, backlog: c_int) -> Result<(), Error> {
        self.listen(backlog)
    }

    fn accept_peer(&self) -> Result<Arc<dyn FileOps>, Error> {
        self.accept()
    }

    fn shutdown(&self, how: c_int) -> Result<(), Error> {
        match self.connected() {
            Some(end) => end.shutdown(how),
            None => Err(code::ENOTCONN),
        }
    }

    fn send_with_control(&self, buf: &[u8], fds: FdPackage) -> Option<ControlSend> {
        match self.connected() {
            Some(end) => end.send_with_control(buf, fds),
            None => Some(Err(code::ENOTCONN)),
        }
    }

    fn recv_with_control(&self, buf: &mut [u8], dontwait: bool) -> Option<ControlRecv> {
        match self.connected() {
            Some(end) => end.recv_with_control(buf, dontwait),
            None => Some(Err(code::ENOTCONN)),
        }
    }

    fn resize(&self, _new_size: usize) -> Result<(), Error> {
        Err(code::EINVAL)
    }

    fn dup(&self, close_on_exec: bool) -> Result<Arc<dyn FileOps>, Error> {
        self.shared.refs.fetch_add(1, Ordering::AcqRel);
        let mut flags = self.flags();
        if close_on_exec {
            flags |= OpenFlags::O_CLOEXEC;
        }
        Ok(Arc::new(Self {
            shared: self.shared.clone(),
            open_flags: AtomicI32::new(libc::O_RDWR | flags.bits()),
            short_header: AtomicBool::new(self.short_header.load(Ordering::Relaxed)),
        }))
    }

    fn stat(&self) -> FileAttr {
        socket_attr()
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
