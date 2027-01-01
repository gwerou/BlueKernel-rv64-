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

//! `epoll` — a descriptor whose readiness set is a caller-managed watch list
//! (`epoll_create1(2)`, `epoll_ctl(2)`, `epoll_wait(2)`).
//!
//! Readiness itself already exists: every descriptor answers
//! [`FileOps::poll_ready`], and the poll path is built on it. An epoll
//! descriptor stores `(fd, events, data)` watches and scans the watched
//! descriptors on each wait, which is enough for level-triggered event loops
//! (mio/tokio style callers drain a ready descriptor until `EAGAIN`, then wait
//! again) without a per-descriptor wait queue.
//!
//! `EPOLLET` is accepted and delivered with level-triggered scanning: an edge
//! caller reads until `EAGAIN`, so a repeat notification is legal and its loop
//! terminates. `EPOLLONESHOT` is honoured: a watch that produced an event is
//! disabled until `EPOLL_CTL_MOD` re-arms it.
//!
//! The watch list is capped at [`EPOLL_MAX_WATCHES`]; a program that needs a
//! larger set gets `ENOSPC` rather than an unbounded allocation from a syscall.

use crate::{
    error::{code, Error},
    scheduler,
    vfs::{
        file::{FileAttr, FileOps, OpenFlags, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT},
        syscalls::current_fd,
        utils::SeekFrom,
    },
};
use alloc::{sync::Arc, vec::Vec};
use core::{
    ffi::c_int,
    sync::atomic::{AtomicI32, Ordering},
};
use spin::Mutex;

/// `epoll_ctl(2)` operations.
pub const EPOLL_CTL_ADD: c_int = 1;
pub const EPOLL_CTL_DEL: c_int = 2;
pub const EPOLL_CTL_MOD: c_int = 3;

/// `struct epoll_event.events` bits, as Linux numbers them.
pub const EPOLLIN: u32 = 0x0001;
pub const EPOLLPRI: u32 = 0x0002;
pub const EPOLLOUT: u32 = 0x0004;
pub const EPOLLERR: u32 = 0x0008;
pub const EPOLLHUP: u32 = 0x0010;
pub const EPOLLRDHUP: u32 = 0x2000;
pub const EPOLLEXCLUSIVE: u32 = 1 << 28;
pub const EPOLLONESHOT: u32 = 1 << 30;
pub const EPOLLET: u32 = 1 << 31;

/// Bits an epoll watch may ask for (plus the modifier flags).
const EPOLL_KNOWN: u32 = EPOLLIN
    | EPOLLPRI
    | EPOLLOUT
    | EPOLLERR
    | EPOLLHUP
    | EPOLLRDHUP
    | EPOLLEXCLUSIVE
    | EPOLLONESHOT
    | EPOLLET;

/// `EPOLL_CLOEXEC`, same bit as `O_CLOEXEC` in the caller ABI.
pub const EPOLL_CLOEXEC: c_int = 0x80000;

/// Cap on watches and on the events one wait can return from the kernel side.
pub const EPOLL_MAX_WATCHES: usize = 128;

/// One `struct epoll_event`: 32-bit mask, 32 bits of padding, 64-bit tag on
/// LP64 targets (matching asm-generic Linux).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub struct EpollEvent {
    pub events: u32,
    pub data: u64,
}

#[cfg(target_pointer_width = "64")]
const _: [(); 16] = [(); core::mem::size_of::<EpollEvent>()];

/// One watched descriptor. `index` is implicit in the vector position.
#[derive(Clone, Copy)]
struct Watch {
    fd: c_int,
    events: u32,
    data: u64,
    disabled: bool,
}

struct EpollInner {
    watches: Vec<Watch>,
}

/// One epoll instance. `dup` shares the instance, as Linux does.
pub struct EpollFile {
    inner: Arc<Mutex<EpollInner>>,
    open_flags: AtomicI32,
}

/// Translate the EPOLL* bits a watch asks for into the kernel `POLL*` bits a
/// descriptor's [`FileOps::poll_ready`] understands.
fn poll_mask(events: u32) -> i16 {
    let mut mask = 0i16;
    if events & EPOLLIN != 0 {
        mask |= POLLIN;
    }
    if events & EPOLLOUT != 0 {
        mask |= POLLOUT;
    }
    if events & EPOLLRDHUP != 0 {
        mask |= POLLIN;
    }
    if events & EPOLLPRI != 0 {
        mask |= 0x0002;
    }
    mask
}

/// Turn the kernel's `POLL*` answer into the watch's requested EPOLL* bits.
/// Error/hangup are always reported, even when the caller did not ask for them.
fn ready_bits(watch: &Watch, revents: i16) -> u32 {
    let mut ready =
        (revents as u32) & (watch.events & (EPOLLIN | EPOLLPRI | EPOLLOUT | EPOLLRDHUP));
    if revents & POLLERR != 0 {
        ready |= EPOLLERR;
    }
    if revents & (POLLHUP | POLLNVAL) != 0 {
        ready |= EPOLLHUP | EPOLLERR;
    }
    if revents & POLLNVAL != 0 {
        // A watched descriptor that has been closed is reported as ready so
        // the caller notices instead of sleeping forever on a dead watch.
        ready |= EPOLLIN;
    }
    ready
}

impl EpollFile {
    /// Create an epoll instance (`epoll_create1(2)`).
    pub fn new_file(flags: c_int) -> Result<Arc<dyn FileOps>, Error> {
        if flags & !EPOLL_CLOEXEC != 0 {
            return Err(code::EINVAL);
        }
        let file_flags = if flags & EPOLL_CLOEXEC != 0 {
            libc::O_CLOEXEC
        } else {
            0
        };
        Ok(Arc::new(Self {
            inner: Arc::new(Mutex::new(EpollInner {
                watches: Vec::new(),
            })),
            open_flags: AtomicI32::new(libc::O_RDWR | file_flags),
        }))
    }

    /// Add, modify or remove a watch (`epoll_ctl(2)`).
    pub fn ctl(&self, op: c_int, fd: c_int, event: Option<EpollEvent>) -> Result<(), Error> {
        if fd < 0 {
            return Err(code::EBADF);
        }
        // Validate that the target is a live descriptor and refuse to nest an
        // epoll inside itself (or another epoll): nested watches would make the
        // readiness scan recursive and are not needed by current callers.
        let target = {
            current_fd!(table, err: Err(code::EBADF));
            table.get_file_ops(fd).ok_or(code::EBADF)?
        };
        if target.downcast_ref::<EpollFile>().is_some() {
            return Err(code::EINVAL);
        }
        let needs_event = matches!(op, EPOLL_CTL_ADD | EPOLL_CTL_MOD);
        if needs_event && event.is_none() {
            return Err(code::EFAULT);
        }
        if !matches!(op, EPOLL_CTL_ADD | EPOLL_CTL_MOD | EPOLL_CTL_DEL) {
            return Err(code::EINVAL);
        }
        let event = event.unwrap_or_default();
        if needs_event && event.events & !EPOLL_KNOWN != 0 {
            return Err(code::EINVAL);
        }
        let mut inner = self.inner.lock();
        match op {
            EPOLL_CTL_ADD => {
                if inner.watches.iter().any(|watch| watch.fd == fd) {
                    return Err(code::EEXIST);
                }
                if inner.watches.len() >= EPOLL_MAX_WATCHES {
                    return Err(code::ENOSPC);
                }
                inner.watches.push(Watch {
                    fd,
                    events: event.events,
                    data: event.data,
                    disabled: false,
                });
                Ok(())
            }
            EPOLL_CTL_MOD => {
                let Some(watch) = inner.watches.iter_mut().find(|watch| watch.fd == fd) else {
                    return Err(code::ENOENT);
                };
                watch.events = event.events;
                watch.data = event.data;
                // MOD re-arms a one-shot watch, as Linux specifies.
                watch.disabled = false;
                Ok(())
            }
            EPOLL_CTL_DEL => {
                let Some(index) = inner.watches.iter().position(|watch| watch.fd == fd) else {
                    return Err(code::ENOENT);
                };
                inner.watches.remove(index);
                Ok(())
            }
            _ => Err(code::EINVAL),
        }
    }

    /// Wait for ready watches. `out` is filled with up to `out.len()` events;
    /// returns the number written, or 0 after the timeout.
    pub fn wait(&self, out: &mut [EpollEvent], timeout_ms: c_int) -> Result<usize, Error> {
        if out.is_empty() {
            return Err(code::EINVAL);
        }
        if timeout_ms < -1 {
            return Err(code::EINVAL);
        }
        let deadline = if timeout_ms > 0 {
            Some(crate::time::Tick::after(crate::time::Tick::from_millis(
                timeout_ms as u64,
            )))
        } else {
            None
        };
        loop {
            let snapshot = {
                let inner = self.inner.lock();
                inner.watches.clone()
            };
            let mut count = 0usize;
            let mut one_shot = [false; EPOLL_MAX_WATCHES];
            for (index, watch) in snapshot.iter().enumerate() {
                if watch.disabled || count == out.len() {
                    continue;
                }
                let revents = crate::vfs::syscalls::poll_ready(watch.fd, poll_mask(watch.events));
                let events = ready_bits(watch, revents);
                if events == 0 {
                    continue;
                }
                out[count] = EpollEvent {
                    events,
                    data: watch.data,
                };
                count += 1;
                if watch.events & EPOLLONESHOT != 0 {
                    one_shot[index] = true;
                }
            }
            if count > 0 {
                let mut inner = self.inner.lock();
                for (index, armed) in one_shot.iter().enumerate() {
                    if *armed && let Some(watch) = inner.watches.get_mut(index) {
                        watch.disabled = true;
                    }
                }
                return Ok(count);
            }
            if timeout_ms == 0 {
                return Ok(0);
            }
            if let Some(deadline) = deadline
                && deadline.is_elapsed()
            {
                return Ok(0);
            }
            scheduler::yield_me();
        }
    }
}

impl FileOps for EpollFile {
    fn seek(&self, _seek_from: SeekFrom) -> Result<usize, Error> {
        Err(code::ESPIPE)
    }

    fn poll_ready(&self, events: i16) -> i16 {
        if events & POLLIN == 0 {
            return 0;
        }
        let snapshot = {
            let inner = self.inner.lock();
            inner.watches.clone()
        };
        for watch in snapshot.iter() {
            if watch.disabled {
                continue;
            }
            let revents = crate::vfs::syscalls::poll_ready(watch.fd, poll_mask(watch.events));
            if ready_bits(watch, revents) != 0 {
                return POLLIN;
            }
        }
        0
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
            inner: self.inner.clone(),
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

/// Install an epoll descriptor (`epoll_create1(2)`).
pub fn epoll_create1(flags: c_int) -> Result<c_int, Error> {
    let file = EpollFile::new_file(flags)?;
    current_fd!(mut fd_manager, err: Err(code::EMFILE));
    Ok(fd_manager.alloc_fd(file))
}

/// Apply `epoll_ctl(2)` to descriptor `epfd`.
pub fn epoll_ctl(
    epfd: c_int,
    op: c_int,
    fd: c_int,
    event: Option<EpollEvent>,
) -> Result<(), Error> {
    let file = {
        current_fd!(table, err: Err(code::EBADF));
        table.get_file_ops(epfd).ok_or(code::EBADF)?
    };
    let Some(epoll) = file.downcast_ref::<EpollFile>() else {
        return Err(code::EINVAL);
    };
    epoll.ctl(op, fd, event)
}

/// Wait on descriptor `epfd` (`epoll_wait(2)` / `epoll_pwait(2)`).
pub fn epoll_wait(epfd: c_int, out: &mut [EpollEvent], timeout_ms: c_int) -> Result<usize, Error> {
    let file = {
        current_fd!(table, err: Err(code::EBADF));
        table.get_file_ops(epfd).ok_or(code::EBADF)?
    };
    let Some(epoll) = file.downcast_ref::<EpollFile>() else {
        return Err(code::EINVAL);
    };
    epoll.wait(out, timeout_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    fn close(fd: c_int) {
        let _ = crate::vfs::syscalls::close(fd);
    }

    #[test]
    fn create_validates_flags() {
        assert_eq!(epoll_create1(0x1), Err(code::EINVAL));
        let epfd = epoll_create1(EPOLL_CLOEXEC).expect("epoll_create1");
        assert!(epfd >= 0);
        close(epfd);
    }

    #[test]
    fn watch_is_ready_after_the_counter_is_signalled() {
        let epfd = epoll_create1(0).expect("epoll_create1");
        let efd = crate::vfs::eventfd::eventfd(0, 0).expect("eventfd");
        assert_eq!(
            epoll_ctl(
                epfd,
                EPOLL_CTL_ADD,
                efd,
                Some(EpollEvent {
                    events: EPOLLIN,
                    data: 0x1234,
                })
            ),
            Ok(())
        );
        let mut out = [EpollEvent::default(); 4];
        assert_eq!(epoll_wait(epfd, &mut out, 0), Ok(0));
        let one = 1u64.to_ne_bytes();
        assert!(crate::vfs::syscalls::write(efd, one.as_ptr(), one.len()) > 0);
        assert_eq!(epoll_wait(epfd, &mut out, 0), Ok(1));
        assert_eq!(out[0].events, EPOLLIN);
        assert_eq!(out[0].data, 0x1234);

        // MOD/DEL operate on the same watch; removing it leaves no events.
        assert_eq!(
            epoll_ctl(
                epfd,
                EPOLL_CTL_MOD,
                efd,
                Some(EpollEvent {
                    events: EPOLLIN | EPOLLONESHOT,
                    data: 0x5678,
                })
            ),
            Ok(())
        );
        assert_eq!(epoll_wait(epfd, &mut out, 0), Ok(1));
        assert_eq!(out[0].events, EPOLLIN);
        assert_eq!(out[0].data, 0x5678);
        // One-shot watch stays quiet until MOD re-arms it.
        assert_eq!(epoll_wait(epfd, &mut out, 0), Ok(0));
        assert_eq!(epoll_ctl(epfd, EPOLL_CTL_DEL, efd, None), Ok(()));
        assert_eq!(epoll_ctl(epfd, EPOLL_CTL_DEL, efd, None), Err(code::ENOENT));
        close(efd);
        close(epfd);
    }

    #[test]
    fn a_dead_descriptor_is_refused() {
        let epfd = epoll_create1(0).expect("epoll_create1");
        assert_eq!(
            epoll_ctl(
                epfd,
                EPOLL_CTL_ADD,
                9999,
                Some(EpollEvent {
                    events: EPOLLIN,
                    data: 0,
                })
            ),
            Err(code::EBADF)
        );
        close(epfd);
    }
}
