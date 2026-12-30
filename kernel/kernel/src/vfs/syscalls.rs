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

//! C API for VFS operations
use crate::{
    error::{code, Error},
    vfs::{
        dcache::Dcache,
        dirent::DirBufferReader,
        file::{File, FileAttr, FileOps, OpenFlags},
        fs::FileSystemInfo,
        inode_mode::{InodeFileType, InodeMode},
        mount, path,
        utils::SeekFrom,
    },
};
use alloc::{slice, string::String, sync::Arc, vec, vec::Vec};
use blueos_infra::no_let_underscore::IgnoreResult;
use core::{
    ffi::{c_char, c_int, c_ulong, c_void, CStr},
    mem::size_of,
    ptr::copy_nonoverlapping,
    time::Duration,
};
use log::{debug, error, warn};

/// Keep the owning process alive for as long as the descriptor table is locked.
macro_rules! current_fd {
    ($guard:pat, err: $err:expr_2021) => {
        #[cfg(enable_process)]
        let owner = match $crate::process::current_process() {
            Some(process) => process,
            None => return $err,
        };
        #[cfg(enable_process)]
        let table = owner.fd_manager();
        #[cfg(not(enable_process))]
        let Some(table) = $crate::vfs::fd_manager::SHARED_FDS.get() else {
            return $err;
        };
        let $guard = table.irqsave_lock();
    };
}
pub(crate) use current_fd;

pub fn mount(
    device_name: *const c_char,
    path: *const c_char,
    filesystemtype: *const c_char,
    _rwflag: c_ulong,
    _data: *const c_void,
) -> c_int {
    if path.is_null() || filesystemtype.is_null() {
        return -libc::EINVAL;
    }

    let target = match unsafe { CStr::from_ptr(path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };

    let fs_type = match unsafe { CStr::from_ptr(filesystemtype).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };

    let device = if device_name.is_null() {
        None
    } else {
        match unsafe { CStr::from_ptr(device_name).to_str() } {
            Ok(s) => Some(s),
            Err(_) => return -libc::EINVAL,
        }
    };

    let Some(dir) = path::lookup_path(target) else {
        warn!("[mount] Invalid target path: {}", target);
        return -libc::EINVAL;
    };

    if dir.inode().type_() != InodeFileType::Directory {
        warn!("[mount] Target path is not a directory: {}", target);
        return -libc::ENOTDIR;
    }

    if dir.is_mount_point() {
        warn!("[mount] Target path already exists: {}", target);
        return -libc::EEXIST;
    }

    let fs = match mount::get_fs(fs_type, device.unwrap_or("")) {
        Some(fs) => fs,
        None => {
            warn!("[mount] Invalid filesystem type: {}", fs_type);
            return -libc::EINVAL;
        }
    };

    let root_dcache = Dcache::new(
        fs.root_inode(),
        dir.name(),
        dir.parent().unwrap().get_weak_ref(),
    );
    match root_dcache.mount(fs) {
        Ok(_) => {
            debug!("[mount] Successfully mounted {} at {}", fs_type, target);
            code::EOK.to_errno()
        }
        Err(e) => e.to_errno(),
    }
}

/// unmount a path
pub fn umount(path: *const c_char) -> c_int {
    if path.is_null() {
        return -libc::EINVAL;
    }

    let target = match unsafe { CStr::from_ptr(path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };

    let Some(dir) = path::lookup_path(target) else {
        warn!("[unmount] Invalid target path: {}", target);
        return -libc::EINVAL;
    };

    match dir.unmount() {
        Ok(_) => {
            debug!("[unmount] Successfully unmounted {}", target);
            code::EOK.to_errno()
        }
        Err(e) => e.to_errno(),
    }
}

/// Open a file
pub fn open(path: *const c_char, flags: c_int, mode: libc::mode_t) -> c_int {
    if path.is_null() {
        return -libc::EINVAL;
    }

    let file_path = match unsafe { CStr::from_ptr(path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };
    debug!(
        "[open] path = {}, flags = {}, mode = {:o}",
        file_path,
        flags_to_string(flags),
        mode
    );

    let file = {
        match path::open_path(file_path, flags, mode) {
            Ok(file) => Arc::new(file),
            Err(e) => return e.to_errno(),
        }
    };

    current_fd!(mut fd_manager, err: -libc::EBADF);
    // POSIX `open` fails with `EMFILE` once the soft `RLIMIT_NOFILE` is
    // reached; without this check `setrlimit` would only be advisory.
    if let Some(limit) = crate::process::nofile_limit()
        && fd_manager.count() >= limit as usize
    {
        return -libc::EMFILE;
    }
    let fd = fd_manager.alloc_fd(file);
    fd as i32
}

pub fn creat(path: *const c_char, mode: libc::mode_t) -> c_int {
    let flags = libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC;
    open(path, flags, mode)
}

/// Close a file descriptor
pub fn dup2(oldfd: i32, newfd: i32) -> i32 {
    current_fd!(mut fd_manager, err: -libc::EBADF);
    // A descriptor at or beyond the soft `RLIMIT_NOFILE` is not addressable,
    // matching Linux's `EBADF` for `dup2`/`fcntl(F_DUPFD)`.
    if newfd >= 0
        && let Some(limit) = crate::process::nofile_limit()
        && newfd as usize >= limit as usize
    {
        return -libc::EBADF;
    }
    match fd_manager.dup2(oldfd, newfd) {
        Ok(fd) => fd,
        Err(e) => e.to_errno(),
    }
}

pub fn close(fd: i32) -> i32 {
    let file_ops = {
        current_fd!(mut fd_manager, err: -libc::EBADF);
        let entry = match fd_manager.get_file_ops(fd) {
            Some(entry) => entry,
            None => return -libc::EBADF,
        };
        fd_manager.free_fd(fd).ignore_result();
        entry
    };

    // A duplicated descriptor shares the same open file description. Only
    // the last reference actually closes the underlying inode/device.
    if Arc::strong_count(&file_ops) > 1 {
        return 0;
    }

    match file_ops.close() {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

/// Read from a file
/// Read into a user buffer (`read(2)`).
///
/// `buf` is a user address: RV64 runs the kernel in M-mode with no `satp`, so
/// the bytes take a page-sized hop through kernel memory on the way out. A
/// caller with no user space (an app thread passing its own buffer) is reached
/// directly, which is what [`stage_through`] decides.
pub fn read(fd: i32, buf: *mut u8, count: usize) -> isize {
    if buf.is_null() {
        return -libc::EINVAL as isize;
    }

    if count == 0 {
        return 0;
    }

    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF as isize);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF as isize,
        }
    };

    stage_through(&file_ops, buf as usize, count, false)
}

/// Read into a kernel buffer the caller owns.
///
/// Same descriptor lookup as [`read`], minus the pointer: the Linux ABI entry
/// stages through its own buffer because a user pointer is only dereferenceable
/// where the kernel and the user share an address space.
pub fn read_into(fd: i32, dst: &mut [u8]) -> isize {
    if dst.is_empty() {
        return 0;
    }
    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF as isize);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF as isize,
        }
    };
    match file_ops.read(dst) {
        Ok(n) => n as isize,
        Err(e) => e.to_errno() as isize,
    }
}

/// Write from a user buffer (`write(2)`).
///
/// The mirror image of [`read`]: the bytes hop in through kernel memory, and a
/// caller without a user space is reached directly.
pub fn write(fd: i32, buf: *const u8, count: usize) -> isize {
    if buf.is_null() {
        return -libc::EINVAL as isize;
    }

    if count == 0 {
        return 0;
    }

    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF as isize);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF as isize,
        }
    };

    stage_through(&file_ops, buf as usize, count, true)
}

/// Positional read (`pread(2)`): read at `offset` without moving the shared
/// file offset. A negative offset or null buffer is `EINVAL`; descriptors that
/// cannot seek report `ESPIPE`.
pub fn pread(fd: i32, buf: *mut u8, count: usize, offset: i64) -> isize {
    if offset < 0 {
        return -libc::EINVAL as isize;
    }
    if count == 0 {
        return 0;
    }
    if buf.is_null() {
        return -libc::EINVAL as isize;
    }

    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF as isize);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF as isize,
        }
    };

    // Staged through the caller's page table like `read`/`write`: a kernel
    // load cannot resolve a user address on RV64, and these entries take the
    // same user buffer `read` does.
    stage_at(&file_ops, buf as usize, count, Some(offset as u64), false)
}

/// Positional write (`pwrite(2)`): write at `offset` without moving the shared
/// file offset. `O_APPEND` is ignored, as POSIX requires for `pwrite`.
pub fn pwrite(fd: i32, buf: *const u8, count: usize, offset: i64) -> isize {
    if offset < 0 {
        return -libc::EINVAL as isize;
    }
    if count == 0 {
        return 0;
    }
    if buf.is_null() {
        return -libc::EINVAL as isize;
    }

    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF as isize);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF as isize,
        }
    };

    stage_at(&file_ops, buf as usize, count, Some(offset as u64), true)
}

/// Create an anonymous pipe (`pipe2(2)`), installing both descriptors in the
/// calling process's fd table.
pub fn pipe2(fds: *mut c_int, flags: c_int) -> c_int {
    crate::vfs::pipe::pipe2(fds, flags)
}

/// Hand a freshly allocated descriptor pair back to the caller.
///
/// Whether the two `c_int`s can be stored directly depends on what the pointer
/// names, and that is decided by asking the process's own table rather than by
/// guessing from the address:
///
/// * a user pointer — one the calling process's page table translates — goes
///   through [`crate::mm::user_access::copy_to_user`]. RV64 runs the kernel in
///   M-mode with no `satp` of its own, so a kernel store there does not resolve
///   the user virtual address at all;
/// * anything else is a kernel address (the kernel unit tests pass a stack
///   array, and a kernel app thread has no process), which the kernel can name
///   directly.
///
/// Callers close both descriptors again when neither path took them, so a bad
/// pointer cannot leak the pair into the fd table.
pub fn write_fd_pair(fds: *mut c_int, pair: [c_int; 2]) -> c_int {
    let width = core::mem::size_of::<c_int>();
    let mut bytes = [0u8; core::mem::size_of::<c_int>() * 2];
    bytes[..width].copy_from_slice(&pair[0].to_ne_bytes());
    bytes[width..].copy_from_slice(&pair[1].to_ne_bytes());

    let addr = fds as usize;
    let copied = crate::mm::user_access::current_root()
        .is_ok_and(|root| crate::mm::user_access::copy_to_user(root, addr, &bytes).is_ok());
    if copied {
        return 0;
    }
    // Not a user address in this process: store it directly. A kernel address
    // needs no translation, and a kernel thread has no user space to ask.
    // SAFETY: `bytes` holds exactly the two slots the caller offered.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), fds as *mut u8, bytes.len()) };
    0
}

/// Flags `send`/`recv` accept on a local pair.
///
/// `MSG_NOSIGNAL` asks for no `SIGPIPE` when the peer is gone; this kernel does
/// not deliver one for a socket write, so accepting it is the whole handling.
/// `MSG_DONTWAIT` is a per-call `O_NONBLOCK`, which the descriptor's own flags
/// already express here. The in-tree `libc` does not export either name for
/// this target, so the Linux values are spelled out.
const MSG_NOSIGNAL: c_int = 0x4000;
const MSG_DONTWAIT: c_int = 0x40;

const LOCAL_SEND_FLAGS: c_int = MSG_NOSIGNAL | MSG_DONTWAIT;

/// Size of the kernel buffer a user range is staged through.
///
/// A user pointer is only reachable by walking the caller's page table, so the
/// bytes take a hop through kernel memory; a page-sized hop keeps the stack
/// cost fixed and still hands the socket large writes.
const USER_STAGE: usize = 4096;

/// One end of a local socket pair, or `None` when `fd` is something else.
///
/// `send`/`recv` need the distinction because the TCP stack keys its own
/// sockets in the same descriptor table.
fn local_socket_ops(fd: c_int) -> Option<Arc<dyn FileOps>> {
    current_fd!(fd_manager, err: None);
    fd_manager
        .get_file_ops(fd)
        .filter(|ops| ops.is_local_socket())
}

/// `send(2)` on a local socket pair, or `None` when `fd` is not one.
///
/// A connected `AF_UNIX` pair carries bytes through the same `write` path
/// `write(2)` uses, so there is no second implementation to keep in step. The
/// `None` case is what lets the syscall entry fall back to the TCP stack.
pub fn send_local(fd: c_int, buf: *const u8, len: usize, flags: c_int) -> Option<isize> {
    if flags & !LOCAL_SEND_FLAGS != 0 {
        return local_socket_ops(fd).map(|_| -libc::EOPNOTSUPP as isize);
    }
    if len == 0 {
        return local_socket_ops(fd).map(|_| 0);
    }
    if buf.is_null() {
        return local_socket_ops(fd).map(|_| -libc::EFAULT as isize);
    }
    let ops = local_socket_ops(fd)?;
    Some(stage_through(&ops, buf as usize, len, true))
}

/// `recv(2)` on a local socket pair, or `None` when `fd` is not one.
pub fn recv_local(fd: c_int, buf: *mut u8, len: usize, flags: c_int) -> Option<isize> {
    if flags & !LOCAL_SEND_FLAGS != 0 {
        return local_socket_ops(fd).map(|_| -libc::EOPNOTSUPP as isize);
    }
    if len == 0 {
        return local_socket_ops(fd).map(|_| 0);
    }
    if buf.is_null() {
        return local_socket_ops(fd).map(|_| -libc::EFAULT as isize);
    }
    let ops = local_socket_ops(fd)?;
    Some(stage_through(&ops, buf as usize, len, false))
}

/// `sockaddr_un` on Linux: a 16-bit family, then the path.
const SOCKADDR_UN_PATH_OFFSET: usize = 2;

/// Longest `sockaddr_un` this layer reads: the family plus `sun_path`.
const SOCKADDR_UN_LEN: usize = SOCKADDR_UN_PATH_OFFSET + 108;

/// Copy a user range into `dst`.
///
/// The same two paths as [`read_user`]: a descriptor-table owner reaches the
/// range through its page table, and a kernel thread with no user space reads
/// it directly.
fn read_user_bytes(at: usize, dst: &mut [u8]) -> bool {
    if at == 0 {
        return false;
    }
    match crate::mm::user_access::current_root() {
        Ok(root) => crate::mm::user_access::copy_from_user(root, dst, at).is_ok(),
        Err(_) => {
            // SAFETY: no user space means the caller is a kernel thread and
            // the range is a buffer it owns.
            unsafe { copy_nonoverlapping(at as *const u8, dst.as_mut_ptr(), dst.len()) };
            true
        }
    }
}

/// The path inside a caller's `sockaddr_un`.
///
/// Only the pathname form is understood: an abstract name (one that starts
/// with NUL) has no entry in this layer's table, and reporting that plainly is
/// better than binding a name nothing can reach.
fn sockaddr_un_path(addr: *const u8, len: usize) -> Result<(String, bool), Error> {
    if addr.is_null() {
        return Err(code::EFAULT);
    }
    let len = core::cmp::min(len, SOCKADDR_UN_LEN);
    if len <= SOCKADDR_UN_PATH_OFFSET {
        return Err(code::EINVAL);
    }
    let mut raw = [0u8; SOCKADDR_UN_LEN];
    if !read_user_bytes(addr as usize, &mut raw[..len]) {
        return Err(code::EFAULT);
    }
    // Two header layouts reach us. The Linux one stores `sa_family_t` (a
    // `u16`) at offset 0; the BSD-derived one stores a length byte followed by
    // a one byte family. Both keep `sun_path` at the same offset, so accept
    // either spelling instead of rejecting a caller that uses the other one.
    let wide_family = u16::from_ne_bytes([raw[0], raw[1]]) as c_int;
    let short_header = wide_family != libc::AF_UNIX;
    let family = if short_header {
        raw[1] as c_int
    } else {
        wide_family
    };
    if family != libc::AF_UNIX {
        return Err(code::EINVAL);
    }
    let path = &raw[SOCKADDR_UN_PATH_OFFSET..len];
    let end = path
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(path.len());
    if end == 0 {
        return Err(code::EINVAL);
    }
    let path = core::str::from_utf8(&path[..end]).map_err(|_| code::EILSEQ)?;
    Ok((String::from(path), short_header))
}

/// Descriptor for `fd` when it is a nameable `AF_UNIX` socket.
fn unix_socket_ops(fd: c_int) -> Option<Arc<dyn FileOps>> {
    let ops = fd_ops(fd)?;
    ops.is_unix_socket().then_some(ops)
}

/// Install one descriptor in the caller's table.
fn install_one(ops: Arc<dyn FileOps>) -> Result<c_int, Error> {
    current_fd!(mut fd_manager, err: Err(code::EMFILE));
    Ok(fd_manager.alloc_fd(ops))
}

/// `socket(AF_UNIX, ...)`, or `None` when the domain belongs to the network
/// stack.
///
/// The distinction matters at the entry: the TCP stack keys its sockets in the
/// same descriptor table, so `AF_INET` has to keep going there, while a local
/// socket is an ordinary [`FileOps`] with a name space of its own.
pub fn unix_socket(domain: c_int, type_: c_int, protocol: c_int) -> Option<c_int> {
    if domain != libc::AF_UNIX {
        return None;
    }
    let created = crate::vfs::unix_socket::UnixSocketFile::new_file(type_, protocol);
    Some(match created {
        Ok(ops) => match install_one(ops) {
            Ok(fd) => fd,
            Err(err) => err.to_errno(),
        },
        Err(err) => err.to_errno(),
    })
}

/// `bind(2)` on a local socket, or `None` when `fd` is not one.
pub fn unix_bind(fd: c_int, addr: *const u8, len: usize) -> Option<c_int> {
    let ops = unix_socket_ops(fd)?;
    Some(
        match (|| -> Result<(), Error> {
            let (path, short_header) = sockaddr_un_path(addr, len)?;
            ops.bind_path(&path, short_header)
        })() {
            Ok(()) => 0,
            Err(err) => err.to_errno(),
        },
    )
}

/// `connect(2)` on a local socket, or `None` when `fd` is not one.
pub fn unix_connect(fd: c_int, addr: *const u8, len: usize) -> Option<c_int> {
    let ops = unix_socket_ops(fd)?;
    Some(
        match (|| -> Result<(), Error> {
            let (path, short_header) = sockaddr_un_path(addr, len)?;
            ops.connect_path(&path, short_header)
        })() {
            Ok(()) => 0,
            Err(err) => err.to_errno(),
        },
    )
}

/// `listen(2)` on a local socket, or `None` when `fd` is not one.
pub fn unix_listen(fd: c_int, backlog: c_int) -> Option<c_int> {
    let ops = unix_socket_ops(fd)?;
    Some(match ops.listen_on(backlog) {
        Ok(()) => 0,
        Err(err) => err.to_errno(),
    })
}

/// `accept(2)` on a local socket, or `None` when `fd` is not one.
///
/// The new descriptor is installed here, so the number the client sees is its
/// own; the peer address is reported as a bare `AF_UNIX` family, because a
/// client that bound no name has none to report. The family goes back in the
/// header spelling this caller used on `bind(2)`, so a reader that checks
/// `sun_family` sees what it wrote.
pub fn unix_accept(fd: c_int, addr: *mut u8, len: *mut u32) -> Option<c_int> {
    let ops = unix_socket_ops(fd)?;
    let accepted = match ops.accept_peer() {
        Ok(accepted) => accepted,
        Err(err) => return Some(err.to_errno()),
    };
    let new_fd = match install_one(accepted) {
        Ok(new_fd) => new_fd,
        Err(err) => return Some(err.to_errno()),
    };
    if !addr.is_null() && !len.is_null() {
        let root = crate::mm::user_access::current_root().ok();
        let capacity = read_user::<u32>(root, len as usize).unwrap_or(0) as usize;
        if capacity >= SOCKADDR_UN_PATH_OFFSET {
            let family_num = libc::AF_UNIX as u16;
            let family = if ops.short_sockaddr_header() {
                // A length byte, then the one byte family.
                [SOCKADDR_UN_LEN as u8, family_num as u8]
            } else {
                family_num.to_ne_bytes()
            };
            let wrote = match root {
                Some(root) => {
                    crate::mm::user_access::copy_to_user(root, addr as usize, &family).is_ok()
                }
                None => {
                    unsafe { copy_nonoverlapping(family.as_ptr(), addr, family.len()) };
                    true
                }
            };
            if wrote {
                write_user::<u32>(root, len as usize, &(SOCKADDR_UN_PATH_OFFSET as u32));
            }
        }
    }
    Some(new_fd)
}

/// Largest option payload either direction stages: a `timeval` is sixteen
/// bytes and the integer options are four, so a frame this size covers every
/// option this kernel answers.
pub const SOCKOPT_MAX: usize = 64;

/// Linux `SOL_SOCKET` option numbers a local socket accepts or answers.
const SOL_SOCKET: c_int = 1;
const SO_REUSEADDR: c_int = 2;
const SO_TYPE: c_int = 3;
const SO_ERROR: c_int = 4;
const SO_SNDBUF: c_int = 7;
const SO_RCVBUF: c_int = 8;
const SO_KEEPALIVE: c_int = 9;
const SO_REUSEPORT: c_int = 15;
const SO_RCVTIMEO: c_int = 20;
const SO_SNDTIMEO: c_int = 21;
const SO_PROTOCOL: c_int = 38;
const SO_DOMAIN: c_int = 39;

/// `setsockopt(2)` on a local socket, or `None` when `fd` is not one.
///
/// The buffers here are already staged into kernel memory by the caller.
/// Local sockets have no knobs that change transport behaviour, so the
/// options a portable program routinely sets before connecting (address
/// reuse, keepalive, buffer sizes, zero timeouts) are accepted and the rest
/// are refused, which is what a caller has to hear to fall back.
pub fn unix_setsockopt(
    fd: c_int,
    level: c_int,
    option_name: c_int,
    option_value: *const u8,
    option_len: usize,
) -> Option<c_int> {
    let _ops = local_socket_ops(fd)?;
    if level != SOL_SOCKET {
        return Some(-libc::ENOPROTOOPT as c_int);
    }
    if option_len != 0 && option_value.is_null() {
        return Some(-libc::EFAULT as c_int);
    }
    match option_name {
        SO_REUSEADDR | SO_KEEPALIVE | SO_SNDBUF | SO_RCVBUF | SO_REUSEPORT => Some(0),
        SO_RCVTIMEO | SO_SNDTIMEO => {
            if option_len < 16 {
                Some(-libc::EINVAL as c_int)
            } else {
                Some(0)
            }
        }
        _ => Some(-libc::ENOPROTOOPT as c_int),
    }
}

/// `getsockopt(2)` on a local socket, or `None` when `fd` is not one.
///
/// `value` is a kernel buffer of `*len` bytes and `len` is updated in place
/// with how much was written, the same contract the Linux call has after the
/// user pointers have been staged.
pub fn unix_getsockopt(
    fd: c_int,
    level: c_int,
    option_name: c_int,
    value: *mut u8,
    len: &mut usize,
) -> Option<c_int> {
    let _ops = local_socket_ops(fd)?;
    if level != SOL_SOCKET {
        return Some(-libc::ENOPROTOOPT as c_int);
    }
    if value.is_null() {
        return Some(-libc::EFAULT as c_int);
    }
    let write_int = |v: c_int, len: &mut usize| -> Option<c_int> {
        if *len < 4 {
            return Some(-libc::EINVAL as c_int);
        }
        // SAFETY: the caller guaranteed `value` points to `*len` writable
        // bytes in kernel memory and we checked at least four of them.
        unsafe { core::ptr::write_unaligned(value as *mut c_int, v) };
        *len = 4;
        Some(0)
    };
    match option_name {
        SO_TYPE => write_int(libc::SOCK_STREAM, len),
        SO_DOMAIN => write_int(libc::AF_UNIX, len),
        SO_PROTOCOL | SO_ERROR => write_int(0, len),
        SO_SNDBUF | SO_RCVBUF => write_int(crate::vfs::unix_socket::SOCKET_CAPACITY as c_int, len),
        SO_RCVTIMEO | SO_SNDTIMEO => {
            if *len < 16 {
                return Some(-libc::EINVAL as c_int);
            }
            // SAFETY: same contract as above, sixteen writable bytes.
            unsafe { core::ptr::write_bytes(value, 0, 16) };
            *len = 16;
            Some(0)
        }
        _ => Some(-libc::ENOPROTOOPT as c_int),
    }
}

/// `shutdown(2)` on a local socket, or `None` when `fd` is not one.
///
/// Both a connected pair and a nameable socket answer: a Wayland connection
/// may be either, and closing a direction is how it says goodbye.
pub fn unix_shutdown(fd: c_int, how: c_int) -> Option<c_int> {
    let ops = local_socket_ops(fd)?;
    Some(match ops.shutdown(how) {
        Ok(()) => 0,
        Err(err) => err.to_errno(),
    })
}

/// Move up to `len` bytes between a user range and `ops`, one stage at a time.
///
/// `to_file` reads the range and writes it to the descriptor (`send`); the
/// other direction reads the descriptor and fills the range (`recv`). Reads
/// stop early and return what was transferred, which is what a stream socket
/// promises: a short result is progress, not an error.
///
/// A caller without a user space — an app thread that passes the syscall its
/// own buffer — is reached directly instead, the same way the fd-array
/// delivery picks its path.
fn stage_through(ops: &Arc<dyn FileOps>, addr: usize, len: usize, to_file: bool) -> isize {
    stage_at(ops, addr, len, None, to_file)
}

/// The same transfer at an explicit offset (`pread`/`pwrite`), which moves
/// bytes without touching the descriptor's shared offset.
fn stage_at(
    ops: &Arc<dyn FileOps>,
    addr: usize,
    len: usize,
    offset: Option<u64>,
    to_file: bool,
) -> isize {
    let root = crate::mm::user_access::current_root().ok();
    let mut stage = [0u8; USER_STAGE];
    let mut done = 0usize;
    while done < len {
        let want = core::cmp::min(USER_STAGE, len - done);
        let chunk = &mut stage[..want];
        let at = addr + done;
        if to_file {
            let staged = match root {
                Some(root) => crate::mm::user_access::copy_from_user(root, chunk, at).is_ok(),
                None => false,
            };
            if !staged {
                // SAFETY: the caller is a kernel thread with no user space, so
                // the range is a kernel buffer it owns.
                unsafe {
                    copy_nonoverlapping(at as *const u8, chunk.as_mut_ptr(), want);
                }
            }
            let written = match offset {
                Some(offset) => ops.write_at(offset + done as u64, chunk),
                None => ops.write(chunk),
            };
            match written {
                Ok(0) => break,
                Ok(n) => {
                    done += n;
                    if n < want {
                        break;
                    }
                }
                Err(e) => {
                    if done == 0 {
                        return e.to_errno() as isize;
                    }
                    break;
                }
            }
        } else {
            let filled = match offset {
                Some(offset) => ops.read_at(offset + done as u64, chunk),
                None => ops.read(chunk),
            };
            let n = match filled {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    if done == 0 {
                        return e.to_errno() as isize;
                    }
                    break;
                }
            };
            let filled = &chunk[..n];
            let copied = match root {
                Some(root) => crate::mm::user_access::copy_to_user(root, at, filled).is_ok(),
                None => false,
            };
            if !copied {
                // SAFETY: as above — no user space means a kernel buffer.
                unsafe {
                    copy_nonoverlapping(filled.as_ptr(), at as *mut u8, n);
                }
            }
            done += n;
            if n < want {
                break;
            }
        }
    }
    done as isize
}

// --- Ancillary data (`SCM_RIGHTS`) ---------------------------------------
//
// A Wayland client hands its `wl_shm` pool to the compositor as a descriptor in
// the ancillary data of a `sendmsg(2)`. The ABI is a run of `cmsghdr`s; the
// numbers inside are only meaningful in the table of the process that installs
// them, so the socket carries kernel objects and the receiver allocates its own
// numbers.

/// `SOL_SOCKET`.
const SOL_SOCKET: c_int = 1;
/// `SCM_RIGHTS`.
const SCM_RIGHTS: c_int = 1;
/// `MSG_CTRUNC`: the caller's control buffer was too small for what arrived.
const MSG_CTRUNC: c_int = 0x8;
/// `cmsghdr` on LP64: `size_t` length, then level and type.
const CMSG_HEADER: usize = 16;

/// Pad a control-message length to the ABI's alignment.
const fn cmsg_align(len: usize) -> usize {
    (len + 7) & !7
}

/// Largest payload one `sendmsg`/`recvmsg` moves, matching the socket queue.
const MSG_MAX_IO: usize = 4096;

/// Read a plain value out of the caller's address space.
///
/// The syscall entry receives user pointers for the message header, the iovec
/// array and the control buffer; all three are copied in before use, because a
/// kernel load cannot resolve a user address on RV64.
fn read_user<T: Copy>(root: Option<usize>, at: usize) -> Option<T> {
    if at == 0 {
        return None;
    }
    let mut value = core::mem::MaybeUninit::<T>::uninit();
    let mut bytes = unsafe {
        slice::from_raw_parts_mut(value.as_mut_ptr() as *mut u8, core::mem::size_of::<T>())
    };
    let copied = match root {
        Some(root) => crate::mm::user_access::copy_from_user(root, bytes, at).is_ok(),
        // No user space: the caller is a kernel thread and the address is its
        // own buffer.
        None => {
            unsafe { copy_nonoverlapping(at as *const u8, bytes.as_mut_ptr(), bytes.len()) };
            true
        }
    };
    if !copied {
        return None;
    }
    Some(unsafe { value.assume_init() })
}

/// Write a plain value into the caller's address space.
fn write_user<T: Copy>(root: Option<usize>, at: usize, value: &T) -> bool {
    if at == 0 {
        return false;
    }
    let bytes =
        unsafe { slice::from_raw_parts(value as *const T as *const u8, core::mem::size_of::<T>()) };
    match root {
        Some(root) => crate::mm::user_access::copy_to_user(root, at, bytes).is_ok(),
        None => {
            unsafe { copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
            true
        }
    }
}

/// Descriptor for `fd`, or `None` when it is not open.
fn fd_ops(fd: c_int) -> Option<Arc<dyn FileOps>> {
    current_fd!(fd_manager, err: None);
    fd_manager.get_file_ops(fd)
}

/// The `SCM_RIGHTS` descriptors named in a control buffer, duplicated into
/// standalone objects.
///
/// A duplicated descriptor is what the sender meant: if it closes its own copy
/// after sending, the receiver still holds a working one.
fn collect_rights(
    root: Option<usize>,
    control: *mut c_void,
    len: usize,
) -> Result<Vec<Arc<dyn FileOps>>, Error> {
    let mut out = Vec::new();
    if control.is_null() || len < CMSG_HEADER {
        return Ok(out);
    }
    let mut raw = vec![0u8; len];
    let copied = match root {
        Some(root) => {
            crate::mm::user_access::copy_from_user(root, &mut raw, control as usize).is_ok()
        }
        None => {
            unsafe { copy_nonoverlapping(control as *const u8, raw.as_mut_ptr(), len) };
            true
        }
    };
    if !copied {
        return Err(code::EFAULT);
    }
    let mut at = 0usize;
    while at + CMSG_HEADER <= len {
        let header_len =
            u64::from_ne_bytes(raw[at..at + 8].try_into().unwrap_or_default()) as usize;
        let level = i32::from_ne_bytes(raw[at + 8..at + 12].try_into().unwrap_or_default());
        let kind = i32::from_ne_bytes(raw[at + 12..at + 16].try_into().unwrap_or_default());
        if header_len < CMSG_HEADER || at + header_len > len {
            break;
        }
        if level == SOL_SOCKET && kind == SCM_RIGHTS {
            let payload = &raw[at + CMSG_HEADER..at + header_len];
            for number in payload.chunks_exact(4) {
                let fd = i32::from_ne_bytes(number.try_into().unwrap_or_default());
                let Some(ops) = fd_ops(fd) else {
                    return Err(code::EBADF);
                };
                out.push(ops.dup(false).map_err(|_| code::EMFILE)?);
            }
        }
        at += cmsg_align(header_len);
    }
    Ok(out)
}

/// The iovec array of a message, copied into kernel memory.
fn read_iovecs(
    root: Option<usize>,
    base: *mut libc::iovec,
    count: c_int,
) -> Result<Vec<libc::iovec>, Error> {
    if count <= 0 || base.is_null() {
        return Ok(Vec::new());
    }
    if count as usize > 64 {
        return Err(code::EINVAL);
    }
    let mut iovs = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        let at = base as usize + index * core::mem::size_of::<libc::iovec>();
        let Some(iov) = read_user::<libc::iovec>(root, at) else {
            return Err(code::EFAULT);
        };
        iovs.push(iov);
    }
    Ok(iovs)
}

/// Install received descriptors into the calling process's table.
///
/// The numbers are the receiver's own; nothing about the sender's numbering
/// survives the hop.
fn install_descriptors(fds: Vec<Arc<dyn FileOps>>) -> Vec<c_int> {
    current_fd!(mut fd_manager, err: Vec::new());
    fds.into_iter()
        .map(|ops| fd_manager.alloc_fd(ops))
        .collect()
}

/// `sendmsg(2)` on a local socket pair, or `None` when `fd` is not one.
///
/// Gathers the iovecs into one buffer, turns any `SCM_RIGHTS` descriptors into
/// kernel objects, and hands both to the socket.
pub fn sendmsg_local(fd: c_int, message: *const libc::msghdr, flags: c_int) -> Option<isize> {
    if message.is_null() {
        return None;
    }
    let ops = fd_ops(fd)?;
    if !ops.is_local_socket() {
        return None;
    }
    if flags & !LOCAL_SEND_FLAGS != 0 {
        return Some(-libc::EOPNOTSUPP as isize);
    }
    let root = crate::mm::user_access::current_root().ok();
    let Some(msg) = read_user::<libc::msghdr>(root, message as usize) else {
        return Some(-libc::EFAULT as isize);
    };
    let iovs = match read_iovecs(root, msg.msg_iov, msg.msg_iovlen) {
        Ok(iovs) => iovs,
        Err(e) => return Some(e.to_errno() as isize),
    };
    let mut data = Vec::new();
    for iov in iovs {
        if iov.iov_len == 0 {
            continue;
        }
        let room = MSG_MAX_IO.saturating_sub(data.len());
        if room == 0 {
            return Some(-libc::EMSGSIZE as isize);
        }
        let want = core::cmp::min(iov.iov_len, room);
        let mut chunk = vec![0u8; want];
        let staged = match root {
            Some(root) => {
                crate::mm::user_access::copy_from_user(root, &mut chunk, iov.iov_base as usize)
                    .is_ok()
            }
            None => {
                unsafe { copy_nonoverlapping(iov.iov_base as *const u8, chunk.as_mut_ptr(), want) };
                true
            }
        };
        if !staged {
            return Some(-libc::EFAULT as isize);
        }
        data.extend_from_slice(&chunk);
    }
    let fds = match collect_rights(root, msg.msg_control, msg.msg_controllen as usize) {
        Ok(fds) => fds,
        Err(e) => return Some(e.to_errno() as isize),
    };
    match ops.send_with_control(&data, fds) {
        Some(Ok(n)) => Some(n as isize),
        Some(Err(e)) => Some(e.to_errno() as isize),
        None => None,
    }
}

/// `recvmsg(2)` on a local socket pair, or `None` when `fd` is not one.
///
/// Reads one message, scatters it over the iovecs, and installs whatever
/// descriptors came with it into the caller's table — the numbers the caller
/// sees are its own, not the sender's.
pub fn recvmsg_local(fd: c_int, message: *mut libc::msghdr, flags: c_int) -> Option<isize> {
    if message.is_null() {
        return None;
    }
    let ops = fd_ops(fd)?;
    if !ops.is_local_socket() {
        return None;
    }
    if flags & !LOCAL_SEND_FLAGS != 0 {
        return Some(-libc::EOPNOTSUPP as isize);
    }
    let root = crate::mm::user_access::current_root().ok();
    let Some(mut msg) = read_user::<libc::msghdr>(root, message as usize) else {
        return Some(-libc::EFAULT as isize);
    };
    let iovs = match read_iovecs(root, msg.msg_iov, msg.msg_iovlen) {
        Ok(iovs) => iovs,
        Err(e) => return Some(e.to_errno() as isize),
    };
    let room: usize = iovs
        .iter()
        .map(|iov| iov.iov_len)
        .fold(0usize, |sum, len| sum.saturating_add(len));
    let mut buf = vec![0u8; core::cmp::min(room, MSG_MAX_IO)];
    let dontwait = flags & MSG_DONTWAIT != 0;
    let (n, fds) = match ops.recv_with_control(&mut buf, dontwait) {
        Some(Ok(pair)) => pair,
        Some(Err(e)) => return Some(e.to_errno() as isize),
        None => return None,
    };

    // Scatter: each iovec takes the next slice, stopping where the message did.
    let mut done = 0usize;
    for iov in &iovs {
        if done >= n || iov.iov_len == 0 {
            break;
        }
        let want = core::cmp::min(iov.iov_len, n - done);
        let chunk = &buf[done..done + want];
        let staged = match root {
            Some(root) => {
                crate::mm::user_access::copy_to_user(root, iov.iov_base as usize, chunk).is_ok()
            }
            None => {
                unsafe { copy_nonoverlapping(chunk.as_ptr(), iov.iov_base as *mut u8, want) };
                true
            }
        };
        if !staged {
            return Some(-libc::EFAULT as isize);
        }
        done += want;
    }

    // Control: install the descriptors under the caller's own numbers. The
    // room the caller offered has to be read before the length is cleared.
    let offered = msg.msg_controllen as usize;
    msg.msg_controllen = 0;
    if !fds.is_empty() {
        let numbers = install_descriptors(fds);
        let need = cmsg_align(CMSG_HEADER + numbers.len() * 4);
        let room = msg.msg_control as usize != 0 && offered >= need;
        if room {
            let mut control = vec![0u8; need];
            control[..8].copy_from_slice(&(CMSG_HEADER + numbers.len() * 4).to_ne_bytes());
            control[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
            control[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
            for (index, number) in numbers.iter().enumerate() {
                let at = CMSG_HEADER + index * 4;
                control[at..at + 4].copy_from_slice(&number.to_ne_bytes());
            }
            let staged = match root {
                Some(root) => {
                    crate::mm::user_access::copy_to_user(root, msg.msg_control as usize, &control)
                        .is_ok()
                }
                None => {
                    unsafe {
                        copy_nonoverlapping(control.as_ptr(), msg.msg_control as *mut u8, need)
                    };
                    true
                }
            };
            if staged {
                msg.msg_controllen = need as libc::socklen_t;
            } else {
                msg.msg_flags |= MSG_CTRUNC;
            }
        } else {
            // No buffer, or one too small: the ABI reports truncation rather
            // than losing the descriptors silently.
            msg.msg_flags |= MSG_CTRUNC;
        }
    }
    if !write_user(root, message as usize, &msg) {
        return Some(-libc::EFAULT as isize);
    }
    Some(done as isize)
}

pub fn ioctl(fd: c_int, request: c_ulong, arg: *mut c_void) -> c_int {
    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF,
        }
    };

    let cmd = request as u32;
    match file_ops.ioctl(cmd, arg as usize) {
        Ok(ret) => ret,
        Err(e) => e.to_errno(),
    }
}

/// Write a kernel buffer the caller owns.
///
/// Same descriptor lookup as [`write`], minus the pointer: the Linux ABI entry
/// stages through its own buffer because a user pointer is only dereferenceable
/// where the kernel and the user share an address space.
pub fn write_into(fd: i32, src: &[u8]) -> isize {
    if src.is_empty() {
        return 0;
    }
    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF as isize);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF as isize,
        }
    };
    match file_ops.write(src) {
        Ok(n) => n as isize,
        Err(e) => e.to_errno() as isize,
    }
}

/// Seek in a file
pub fn lseek(fd: i32, offset: i64, whence: i32) -> i64 {
    let seek_from = match whence {
        0 => {
            if offset < 0 {
                return -libc::EINVAL as i64;
            }
            SeekFrom::Start(offset as u64)
        }
        1 => SeekFrom::Current(offset),
        2 => SeekFrom::End(offset),
        _ => return -libc::EINVAL as i64,
    };

    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF as i64);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF as i64,
        }
    };

    match file_ops.seek(seek_from) {
        Ok(n) => n as i64,
        Err(e) => e.to_errno() as i64,
    }
}

pub fn truncate(path: *const c_char, length: libc::off_t) -> c_int {
    if path.is_null() {
        return -libc::EINVAL;
    }

    let file_path = match unsafe { CStr::from_ptr(path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };
    debug!("truncate: path = {}, length = {}", file_path, length);

    let file = match path::lookup_path(file_path) {
        Some(entry) => entry,
        None => return -libc::EINVAL,
    };
    match file.resize(length as usize) {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

pub fn ftruncate(fd: i32, length: libc::off_t) -> c_int {
    debug!("ftruncate: fd = {}, length = {}", fd, length);

    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF,
        }
    };

    match file_ops.resize(length as usize) {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

pub fn fcntl(fd: i32, cmd: c_int, args: usize) -> c_int {
    debug!("fcntl: fd = {}, cmd = {}, args = {}", fd, cmd, args);
    const FD_CLOEXEC: c_int = 1;

    match cmd {
        libc::F_DUPFD => {
            current_fd!(mut fd_manager, err: -libc::EBADF);
            let new_fd = match fd_manager.dup_fd(fd, args as c_int, false) {
                Ok(fd) => fd,
                Err(err) => return err.to_errno(),
            };
            new_fd as c_int
        }
        libc::F_DUPFD_CLOEXEC => {
            current_fd!(mut fd_manager, err: -libc::EBADF);
            let new_fd = match fd_manager.dup_fd(fd, args as c_int, true) {
                Ok(fd) => fd,
                Err(err) => return err.to_errno(),
            };
            new_fd as c_int
        }
        libc::F_GETFD => {
            current_fd!(fd_manager, err: -libc::EBADF);
            let fd_entry = match fd_manager.get_file_ops(fd) {
                Some(entry) => entry,
                None => return -libc::EBADF,
            };
            if fd_entry.flags().contains(OpenFlags::O_CLOEXEC) {
                FD_CLOEXEC
            } else {
                0
            }
        }
        libc::F_SETFD => {
            let flags = args as c_int;
            if flags & !FD_CLOEXEC != 0 {
                return -libc::ENOSYS;
            }

            let is_cloexec = (args as c_int) & FD_CLOEXEC != 0;

            current_fd!(fd_manager, err: -libc::EBADF);
            let fd_entry = match fd_manager.get_file_ops(fd) {
                Some(entry) => entry,
                None => return -libc::EBADF,
            };
            if is_cloexec {
                fd_entry.set_flags(fd_entry.flags() | OpenFlags::O_CLOEXEC);
            } else {
                fd_entry.set_flags(fd_entry.flags() & !OpenFlags::O_CLOEXEC);
            }
            0
        }
        libc::F_GETFL => {
            current_fd!(fd_manager, err: -libc::EBADF);
            let fd_entry = match fd_manager.get_file_ops(fd) {
                Some(entry) => entry,
                None => return -libc::EBADF,
            };
            fd_entry.flags().bits() as c_int
        }
        libc::F_SETFL => {
            // this operation can change only O_NONBLOCK for now
            current_fd!(fd_manager, err: -libc::EBADF);
            let fd_entry = match fd_manager.get_file_ops(fd) {
                Some(entry) => entry,
                None => return -libc::EBADF,
            };

            let oflags = args as c_int;
            if oflags & libc::O_NONBLOCK == 0 {
                fd_entry.set_flags(fd_entry.flags() & !OpenFlags::O_NONBLOCK);
            } else {
                fd_entry.set_flags(fd_entry.flags() | OpenFlags::O_NONBLOCK);
            }
            0
        }

        _ => -libc::ENOSYS,
    }
}

pub fn link(old_path: *const c_char, new_path: *const c_char) -> c_int {
    if old_path.is_null() || new_path.is_null() {
        return -libc::EINVAL;
    }

    let old_path = match unsafe { CStr::from_ptr(old_path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::ENOENT,
    };

    let new_path = match unsafe { CStr::from_ptr(new_path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };

    if old_path.ends_with('/') {
        warn!("[link] Cannot link to a directory: {}", old_path);
        return -libc::EPERM;
    }

    if new_path.ends_with('/') {
        warn!("[link] new path is a directory: {}", new_path);
        return -libc::ENOENT;
    }

    let old_dentry = match path::lookup_path(old_path) {
        Some(dentry) => dentry,
        None => return -libc::ENOENT,
    };
    let (new_dir, new_name) = match path::find_parent_and_name(new_path) {
        Some(result) => result,
        None => return -libc::ENOENT,
    };

    match new_dir.link(&old_dentry, new_name) {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

pub fn symlink(target: *const c_char, linkpath: *const c_char) -> c_int {
    if target.is_null() || linkpath.is_null() {
        return -libc::EINVAL;
    }
    let target = match unsafe { CStr::from_ptr(target).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };
    let linkpath = match unsafe { CStr::from_ptr(linkpath).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };
    if target.is_empty() {
        return -libc::ENOENT;
    }
    if linkpath.ends_with('/') {
        return -libc::ENOTDIR;
    }
    let Some((dir, name)) = path::find_parent_and_name(linkpath) else {
        return -libc::ENOENT;
    };
    match dir.create_symlink(name, target) {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

pub fn readlink(path: *const c_char, buf: *mut u8, bufsiz: usize) -> isize {
    if path.is_null() || buf.is_null() || bufsiz == 0 {
        return -libc::EINVAL as isize;
    }
    let path = match unsafe { CStr::from_ptr(path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL as isize,
    };
    let Some((dir, name)) = path::find_parent_and_name(path) else {
        return -libc::ENOENT as isize;
    };
    let entry = match dir.lookup(name) {
        Ok(entry) => entry,
        Err(e) => return e.to_errno() as isize,
    };
    if entry.type_() != InodeFileType::SymLink {
        return -libc::EINVAL as isize;
    }
    let slice = unsafe { slice::from_raw_parts_mut(buf, bufsiz) };
    match entry.inode().readlink(slice) {
        Ok(n) => n as isize,
        Err(e) => e.to_errno() as isize,
    }
}

pub fn rename(old_path: *const c_char, new_path: *const c_char) -> c_int {
    if old_path.is_null() || new_path.is_null() {
        return -libc::EINVAL;
    }

    let old_path = match unsafe { CStr::from_ptr(old_path).to_str() } {
        Ok(path) => path,
        Err(_) => return -libc::EINVAL,
    };
    let new_path = match unsafe { CStr::from_ptr(new_path).to_str() } {
        Ok(path) => path,
        Err(_) => return -libc::EINVAL,
    };

    let (old_dir, old_name) = match path::find_parent_and_name(old_path) {
        Some(result) => result,
        None => return -libc::ENOENT,
    };
    let (new_dir, new_name) = match path::find_parent_and_name(new_path) {
        Some(result) => result,
        None => return -libc::ENOENT,
    };

    debug!("[rename] {} -> {}", old_path, new_path);
    match old_dir.rename(old_name, &new_dir, new_name) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

pub fn unlink(path: *const c_char) -> c_int {
    if path.is_null() {
        return -libc::EINVAL;
    }

    let file_path = match unsafe { CStr::from_ptr(path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };

    if file_path.ends_with('/') {
        warn!("[unlink] Cannot unlink a directory: {}", file_path);
        return -libc::EISDIR;
    }

    let Some((dir, name)) = path::find_parent_and_name(file_path) else {
        warn!("[unlink] Invalid path: {}", file_path);
        return -libc::EINVAL;
    };

    debug!("[unlink] file_path = {}", file_path);

    match dir.unlink(name) {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

pub fn mkdir(path: *const c_char, mode: libc::mode_t) -> i32 {
    if path.is_null() {
        return -libc::EINVAL;
    }

    let file_path = match unsafe { CStr::from_ptr(path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };

    let (dir, name) = match path::find_parent_and_name(file_path) {
        Some((dir, name)) => (dir, name),
        None => return -libc::EINVAL,
    };

    match dir.new_child(
        name,
        InodeFileType::Directory,
        InodeMode::from(mode),
        || None,
    ) {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

pub fn rmdir(path: *const c_char) -> c_int {
    if path.is_null() {
        return -libc::EINVAL;
    }

    let file_path = match unsafe { CStr::from_ptr(path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };

    if file_path == "/" {
        warn!("Cannot remove root directory");
        return -libc::EBUSY;
    }

    let Some((dir, name)) = path::find_parent_and_name(file_path) else {
        warn!("Invalid path: {}", file_path);
        return -libc::EINVAL;
    };

    match dir.rmdir(name.trim_end_matches('/')) {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

pub fn getdents(fd: i32, buf: *mut u8, buf_len: usize) -> c_int {
    let mut start = 0;
    getdents_batch(fd, buf, buf_len, &mut start)
}

/// Read directory entries and also report the offset the batch started at.
///
/// An ABI that renders the kernel's own `struct dirent` needs only the byte
/// count; one that renders a different layout has to translate the entries and
/// still hand the caller a usable cookie, which means it needs to know where in
/// the directory this batch began. `start` carries that back, so both callers
/// share one descriptor lookup. Returns the bytes written, or a negative errno.
pub fn getdents_batch(fd: i32, buf: *mut u8, buf_len: usize, start: &mut usize) -> c_int {
    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF,
        }
    };

    let file = match file_ops.downcast_ref::<File>() {
        Some(file) => file,
        None => return -libc::EBADF,
    };
    if file.type_() != InodeFileType::Directory {
        return -libc::ENOTDIR;
    }

    *start = file.offset();
    let buf = unsafe { slice::from_raw_parts_mut(buf, buf_len) };
    let mut reader = DirBufferReader::new(buf);

    match file.getdents(&mut reader) {
        // `File::getdents` reports how many *entries* it wrote; every caller of
        // this function reads the return value as a *byte count*, which is what
        // the reader accumulated.
        Ok(_) => reader.recv_len() as c_int,
        Err(e) => e.to_errno(),
    }
}

/// Put a directory's position back to `offset` entries.
///
/// `getdents_batch` advances the position for every entry it rendered, so a
/// caller that could only describe some of them has to say where to resume.
pub fn setdents_offset(fd: i32, offset: usize) -> c_int {
    let file = {
        current_fd!(fd_manager, err: -libc::EBADF);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF,
        }
    };
    let Some(file) = file.downcast_ref::<File>() else {
        return -libc::EBADF;
    };
    file.set_offset(offset);
    0
}

#[repr(C)]
pub struct Timespec {
    pub tv_sec: libc::time_t,
    pub tv_nsec: libc::c_long,
}

crate::static_assert!(size_of::<Timespec>() == size_of::<libc::timespec>());

impl From<Duration> for Timespec {
    fn from(duration: Duration) -> Timespec {
        let sec = duration.as_secs() as libc::time_t;
        let nsec = duration.subsec_nanos() as libc::c_long;
        debug_assert!(sec >= 0); // nsec >= 0 always holds
        Timespec {
            tv_sec: sec,
            tv_nsec: nsec,
        }
    }
}

impl From<Timespec> for Duration {
    fn from(timespec: Timespec) -> Self {
        Duration::new(timespec.tv_sec as u64, timespec.tv_nsec as u32)
    }
}

#[repr(C)]
pub struct Stat {
    pub st_dev: libc::dev_t,
    pub st_ino: libc::ino_t,
    pub st_mode: libc::mode_t,
    pub st_nlink: libc::nlink_t,
    pub st_uid: libc::uid_t,
    pub st_gid: libc::gid_t,
    pub st_rdev: libc::dev_t,
    pub st_size: libc::off_t,
    // On LP64 `st_size` fills the 4 bytes the 32-bit layout spent on padding,
    // keeping every later field at the same offset.
    #[cfg(target_pointer_width = "32")]
    __st_size_padding: libc::c_int,
    pub st_atim: Timespec,
    pub st_mtim: Timespec,
    pub st_ctim: Timespec,
    pub st_blksize: libc::blksize_t,
    pub st_blocks: libc::blkcnt_t,
    __st_spare: [libc::c_int; 2usize],
}

/// `FileAttr` behind a descriptor.
///
/// The Linux ABI table fills the caller's own struct layout, so it wants the
/// attribute rather than this module's [`Stat`]; going through the same
/// descriptor lookup keeps both tables reporting the same inode.
pub fn file_attr_of(fd: i32) -> Option<FileAttr> {
    current_fd!(fd_manager, err: None);
    fd_manager.get_file_ops(fd).map(|ops| ops.stat())
}

/// `FileAttr` of a path, resolved through the same lookup `stat(2)` uses.
pub fn path_attr(path: &str) -> Option<FileAttr> {
    path::lookup_path(path).map(|entry| entry.inode().file_attr())
}

impl From<FileAttr> for Stat {
    fn from(attr: FileAttr) -> Self {
        Self {
            st_dev: attr.dev as libc::dev_t,
            st_ino: attr.ino as libc::ino_t,
            st_nlink: attr.nlinks as libc::nlink_t,
            st_mode: attr.mode as libc::mode_t,
            st_uid: attr.uid as libc::uid_t,
            st_gid: attr.gid as libc::gid_t,
            st_rdev: attr.rdev as libc::dev_t,
            st_size: attr.size as libc::off_t,
            #[cfg(target_pointer_width = "32")]
            __st_size_padding: 0,
            st_blksize: attr.blk_size as libc::blksize_t,
            st_blocks: (attr.blocks * (attr.blk_size / 512)) as libc::blkcnt_t,
            st_atim: attr.atime.into(),
            st_mtim: attr.mtime.into(),
            st_ctim: attr.ctime.into(),
            __st_spare: [0; 2],
        }
    }
}
crate::static_assert!(size_of::<Stat>() == size_of::<libc::stat>());

pub fn stat(path: *const c_char, buf: *mut Stat) -> c_int {
    if path.is_null() || buf.is_null() {
        return -libc::EINVAL;
    }

    let path_str = match unsafe { CStr::from_ptr(path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };

    let dir_entry = match path::lookup_path(path_str) {
        Some(entry) => entry,
        None => return -libc::EINVAL,
    };
    let file_attr = dir_entry.inode().file_attr();

    let stat = Stat::from(file_attr);
    unsafe {
        copy_nonoverlapping(&stat, buf, 1);
    }
    0
}

pub fn fstat(fd: i32, buf: *mut Stat) -> c_int {
    debug!("fstat: fd = {}", fd);

    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF,
        }
    };

    let file_attr = file_ops.stat();
    let stat = Stat::from(file_attr);
    if buf.is_null() {
        return -libc::EFAULT;
    }
    unsafe {
        copy_nonoverlapping(&stat, buf, 1);
    }
    0
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Statfs {
    pub f_type: libc::c_ulong,
    pub f_bsize: libc::c_ulong,
    pub f_blocks: libc::fsblkcnt_t,
    pub f_bfree: libc::fsblkcnt_t,
    pub f_bavail: libc::fsblkcnt_t,
    pub f_files: libc::fsfilcnt_t,
    pub f_ffree: libc::fsfilcnt_t,
    pub f_fsid: u64,
    pub f_namelen: libc::c_ulong,
    pub f_frsize: libc::c_ulong,
    pub f_flags: libc::c_ulong,
    pub f_spare: [libc::c_ulong; 4],
}

impl From<FileSystemInfo> for Statfs {
    fn from(info: FileSystemInfo) -> Self {
        Self {
            f_type: info.magic as libc::c_ulong,
            f_bsize: info.bsize as libc::c_ulong,
            f_frsize: info.frsize as libc::c_ulong,
            f_blocks: info.blocks as libc::fsblkcnt_t,
            f_bfree: info.bfree as libc::fsblkcnt_t,
            f_bavail: info.bavail as libc::fsblkcnt_t,
            f_files: info.files as libc::fsfilcnt_t,
            f_ffree: info.ffree as libc::fsfilcnt_t,
            f_fsid: info.fsid,
            f_namelen: info.namelen as libc::c_ulong,
            f_flags: info.flags as libc::c_ulong,
            f_spare: [0; 4],
        }
    }
}
crate::static_assert!(size_of::<Statfs>() == size_of::<libc::statfs>());

pub fn statfs(path: *const c_char, buf: *mut Statfs) -> c_int {
    if path.is_null() || buf.is_null() {
        return -libc::EINVAL;
    }

    let path_str = match unsafe { CStr::from_ptr(path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };

    let dir_entry = match path::lookup_path(path_str) {
        Some(entry) => entry,
        None => return -libc::EINVAL,
    };
    let fs_info = if let Some(fs) = dir_entry.fs() {
        fs.fs_info()
    } else {
        return -libc::EAGAIN;
    };

    let statvfs = Statfs::from(fs_info);
    unsafe {
        copy_nonoverlapping(&statvfs, buf, 1);
    }
    0
}

pub fn fstatfs(fd: i32, buf: *mut Statfs) -> c_int {
    debug!("fstat: fd = {}", fd);

    let file_ops = {
        current_fd!(fd_manager, err: -libc::EBADF);
        match fd_manager.get_file_ops(fd) {
            Some(ops) => ops,
            None => return -libc::EBADF,
        }
    };
    let file = match file_ops.downcast_ref::<File>() {
        Some(file) => file,
        None => return -libc::EBADF,
    };

    let fs_info = file.fs_info();
    let statvfs = Statfs::from(fs_info);
    unsafe {
        copy_nonoverlapping(&statvfs, buf, 1);
    }
    0
}

/// Change the working directory to `path`.
///
/// Resolution is the same one `open` uses, so a relative `path` is taken
/// against the current working directory and `..` walks up. A path that does
/// not resolve is `ENOENT`, and a path that resolves to something that is not a
/// directory is `ENOTDIR` — the two answers a shell's `cd` has to tell apart.
pub fn chdir(path: *const c_char) -> c_int {
    if path.is_null() {
        return -libc::EINVAL;
    }

    let path_str = match unsafe { CStr::from_ptr(path).to_str() } {
        Ok(s) => s,
        Err(_) => return -libc::EINVAL,
    };

    let dir_entry = match path::lookup_path(path_str) {
        Some(entry) => entry,
        None => return -libc::ENOENT,
    };
    // `set_working_dir` takes any node, so without this check `cd somefile`
    // would succeed and every later relative lookup would fail with ENOTDIR.
    if dir_entry.type_() != InodeFileType::Directory {
        return -libc::ENOTDIR;
    }

    match path::set_working_dir(dir_entry.clone()) {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

/// The directory a descriptor names, for the calls that resolve a path against
/// one (`openat` and friends) and for `fchdir`.
///
/// # Errors
/// - [`code::EBADF`] — no descriptor `fd`, or it is not backed by a file.
/// - [`code::ENOTDIR`] — the descriptor names something that is not a directory.
pub fn dir_of_fd(fd: i32) -> Result<Arc<Dcache>, crate::error::Error> {
    current_fd!(fd_manager, err: Err(code::EBADF));
    let Some(ops) = fd_manager.get_file_ops(fd) else {
        return Err(code::EBADF);
    };
    let Some(file) = ops.downcast_ref::<File>() else {
        return Err(code::EBADF);
    };
    let dir = file.dcache();
    if dir.type_() != InodeFileType::Directory {
        return Err(code::ENOTDIR);
    }
    Ok(dir)
}

/// `fchdir(2)`: make the directory open on `fd` the working directory.
pub fn fchdir(fd: i32) -> c_int {
    match dir_of_fd(fd) {
        Ok(dir) => match path::set_working_dir(dir) {
            Ok(_) => 0,
            Err(e) => e.to_errno(),
        },
        Err(e) => e.to_errno(),
    }
}

pub fn getcwd(buf: *mut c_char, len: usize) -> c_int {
    if buf.is_null() || len == 0 {
        return -libc::EINVAL;
    }

    let cwd = path::get_working_dir();
    let cwd_str = cwd.get_full_path();
    let cwd_str_len = cwd_str.len();
    if cwd_str_len > len - 1 {
        return -libc::ERANGE;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(cwd_str.as_ptr(), buf as *mut u8, cwd_str_len);
        *(buf as *mut u8).add(cwd_str_len) = 0;
    }
    cwd_str_len as c_int
}

/// Convert open flags to readable string for debugging
fn flags_to_string(flags: c_int) -> String {
    let mut result = String::new();

    // Check access mode
    match flags & libc::O_ACCMODE {
        x if x == libc::O_RDONLY => result.push_str("O_RDONLY"),
        x if x == libc::O_WRONLY => result.push_str("O_WRONLY"),
        x if x == libc::O_RDWR => result.push_str("O_RDWR"),
        _ => result.push_str("O_UNKNOWN"),
    }

    // Check creation flags
    if flags & libc::O_CREAT != 0 {
        result.push_str("| O_CREAT");
    }
    if flags & libc::O_EXCL != 0 {
        result.push_str("| O_EXCL");
    }
    if flags & libc::O_TRUNC != 0 {
        result.push_str("| O_TRUNC");
    }
    if flags & libc::O_APPEND != 0 {
        result.push_str("| O_APPEND");
    }
    if flags & libc::O_NONBLOCK != 0 {
        result.push_str("| O_NONBLOCK");
    }
    if flags & libc::O_SYNC != 0 {
        result.push_str("| O_SYNC");
    }
    // Add directory-related flags
    if flags & libc::O_DIRECTORY != 0 {
        result.push_str("| O_DIRECTORY");
    }
    if flags & libc::O_NOFOLLOW != 0 {
        result.push_str("| O_NOFOLLOW");
    }
    if flags & libc::O_CLOEXEC != 0 {
        result.push_str("| O_CLOEXEC");
    }
    result
}

/// Non-blocking readiness query for one descriptor, used by `poll(2)`.
/// Returns the subset of `events` that is ready plus `POLLNVAL` for an
/// unknown descriptor; negative descriptors are ignored.
pub fn poll_ready(fd: c_int, events: i16) -> i16 {
    use crate::vfs::file::POLLNVAL;
    if fd < 0 {
        return 0;
    }
    current_fd!(table, err: POLLNVAL);
    match table.get_file_ops(fd) {
        Some(ops) => ops.poll_ready(events),
        None => POLLNVAL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::dirent::{Dirent, DirentType};
    use blueos_test_macro::test;
    use libc;

    // Mock data for testing
    const TEST_PATH: *const c_char = c"/test/file.txt".as_ptr() as *const c_char;
    const TEST_DIR: *const c_char = c"/test".as_ptr() as *const c_char;
    const TEST_SUB_DIR: *const c_char = c"/test/subdir".as_ptr() as *const c_char;
    const ROOT_DIR: *const c_char = c"/".as_ptr() as *const c_char;

    #[test]
    fn test_open_invalid_path() {
        // Test with null pointer
        let result = open(core::ptr::null(), libc::O_RDONLY, 0o644);
        assert_eq!(result, code::EINVAL.to_errno());
    }

    #[test]
    fn test_open_create_file() {
        let result = mkdir(TEST_DIR, 0o755);
        assert_eq!(result, code::EOK.to_errno());

        let fd = open(TEST_PATH, libc::O_CREAT | libc::O_WRONLY, 0o644);
        assert!(fd > 0);

        let result = close(fd);
        assert_eq!(result, code::EOK.to_errno());

        let fd = open(TEST_PATH, libc::O_WRONLY, 0o644);
        assert!(fd > 0);

        let result = close(fd);
        assert_eq!(result, code::EOK.to_errno());

        let result = unlink(TEST_PATH);
        assert_eq!(result, code::EOK.to_errno());

        let result = rmdir(TEST_DIR);
        assert_eq!(result, code::EOK.to_errno());
    }

    #[test]
    fn test_close_invalid_fd() {
        // Test closing invalid file descriptor
        let result = close(-1);
        assert_eq!(result, code::EBADF.to_errno());

        let result = close(1000);
        assert_eq!(result, code::EBADF.to_errno());
    }

    #[test]
    fn test_read_invalid_params() {
        // Test with null buffer
        let result = read(0, core::ptr::null_mut(), 100);
        assert_eq!(result, code::EINVAL.to_errno() as isize);

        // Test with invalid fd
        let mut buffer = [0u8; 100];
        let result = read(-1, buffer.as_mut_ptr(), 100);
        assert_eq!(result, code::EBADF.to_errno() as isize);
    }

    #[test]
    fn test_write_invalid_fd() {
        let result = write(-1, b"test".as_ptr(), 4);
        assert_eq!(result, code::EBADF.to_errno() as isize);
    }

    #[test]
    fn test_lseek_invalid_params() {
        // Test with invalid file descriptor
        let result = lseek(-1, 0, libc::SEEK_SET);
        assert_eq!(result, code::EBADF.to_errno() as i64);

        // Test with invalid whence
        let result = lseek(0, 0, 999);
        assert_eq!(result, code::EINVAL.to_errno() as i64);

        // Test with negative offset for SEEK_SET
        let result = lseek(0, -1, libc::SEEK_SET);
        assert_eq!(result, code::EINVAL.to_errno() as i64);
    }

    #[test]
    fn test_mkdir_invalid_path() {
        // Test with empty path
        let result = mkdir(core::ptr::null(), 0o755);
        assert_eq!(result, code::EINVAL.to_errno());

        // Test with root path
        let result = mkdir(ROOT_DIR, 0o755);
        assert_eq!(result, code::EEXIST.to_errno());
    }

    #[test]
    fn test_rmdir_invalid_path() {
        // Test with empty path
        let result = rmdir(core::ptr::null());
        assert_eq!(result, code::EINVAL.to_errno());

        // Test with non-existent path
        let result = rmdir(TEST_DIR);
        assert_eq!(result, code::ENOENT.to_errno());
    }

    #[test]
    fn test_rename_invalid_path() {
        assert_eq!(
            rename(core::ptr::null(), TEST_PATH),
            code::EINVAL.to_errno()
        );
        assert_eq!(
            rename(TEST_PATH, core::ptr::null()),
            code::EINVAL.to_errno()
        );
    }

    #[test]
    fn test_rename_missing_source() {
        let new_path = c"/test/new.txt".as_ptr() as *const c_char;
        assert_eq!(rename(TEST_PATH, new_path), code::ENOENT.to_errno());
    }

    #[test]
    fn test_rename_existing_target() {
        let old_path = c"/rename-old".as_ptr() as *const c_char;
        let new_path = c"/rename-new".as_ptr() as *const c_char;
        let old_fd = open(old_path, libc::O_CREAT | libc::O_WRONLY, 0o644);
        let new_fd = open(new_path, libc::O_CREAT | libc::O_WRONLY, 0o644);
        assert!(old_fd > 0);
        assert!(new_fd > 0);
        assert_eq!(close(old_fd), code::EOK.to_errno());
        assert_eq!(close(new_fd), code::EOK.to_errno());
        assert_eq!(rename(old_path, new_path), code::EEXIST.to_errno());
        assert_eq!(unlink(old_path), code::EOK.to_errno());
        assert_eq!(unlink(new_path), code::EOK.to_errno());
    }

    #[test]
    fn test_rename_rejects_descendant_target() {
        let source = c"/rename-dir".as_ptr() as *const c_char;
        let child = c"/rename-dir/child".as_ptr() as *const c_char;
        let target = c"/rename-dir/child/moved".as_ptr() as *const c_char;
        assert_eq!(mkdir(source, 0o755), code::EOK.to_errno());
        assert_eq!(mkdir(child, 0o755), code::EOK.to_errno());
        assert_eq!(rename(source, target), code::EINVAL.to_errno());
        assert_eq!(rmdir(child), code::EOK.to_errno());
        assert_eq!(rmdir(source), code::EOK.to_errno());
    }

    #[test]
    fn test_dir() {
        let result = open(TEST_DIR, libc::O_RDONLY, 0o755);
        assert_eq!(result, code::ENOENT.to_errno());

        let result = mkdir(TEST_DIR, 0o755);
        assert_eq!(result, code::EOK.to_errno());

        let result = rmdir(TEST_DIR);
        assert_eq!(result, code::EOK.to_errno());
    }

    #[test]
    fn test_sub_dir() {
        let result = open(TEST_DIR, libc::O_RDONLY, 0o755);
        assert_eq!(result, code::ENOENT.to_errno());

        let result = mkdir(TEST_SUB_DIR, 0o755);
        assert_eq!(result, code::EINVAL.to_errno());

        let result = mkdir(TEST_DIR, 0o755);
        assert_eq!(result, code::EOK.to_errno());

        let result = mkdir(TEST_SUB_DIR, 0o755);
        assert_eq!(result, code::EOK.to_errno());

        let dir = open(TEST_SUB_DIR, libc::O_RDONLY, 0o755);
        assert!(dir > 0);

        let mut buf = [0u8; 256];
        let len = getdents(dir, buf.as_mut_ptr(), buf.len());
        assert!(len > 0);

        let result = close(dir);
        assert_eq!(result, code::EOK.to_errno());

        let result = rmdir(TEST_DIR);
        assert_eq!(result, code::ENOTEMPTY.to_errno());

        let result = rmdir(TEST_SUB_DIR);
        assert_eq!(result, code::EOK.to_errno());

        let result = rmdir(TEST_DIR);
        assert_eq!(result, code::EOK.to_errno());
    }

    #[test]
    fn test_fcntl_invalid_params() {
        // Test F_GETFD with invalid fd
        let result = fcntl(-1, libc::F_GETFD, 0);
        assert_eq!(result, code::EBADF.to_errno());

        // Test F_SETFD with invalid fd
        let result = fcntl(-1, libc::F_SETFD, 0);
        assert_eq!(result, code::EBADF.to_errno());

        // Test F_SETFD with invalid flags
        let result = fcntl(0, libc::F_SETFD, 256); // flags > u8::MAX
        assert_eq!(result, code::ENOSYS.to_errno());

        // Test unsupported command
        let result = fcntl(0, 999, 0);
        assert_eq!(result, code::ENOSYS.to_errno());
    }

    #[test]
    fn test_fcntl_dupfd() {
        // Test F_DUPFD with invalid source fd
        let result = fcntl(-1, libc::F_DUPFD, 0);
        assert_eq!(result, code::EBADF.to_errno());

        // Test F_DUPFD_CLOEXEC with invalid source fd
        let result = fcntl(-1, libc::F_DUPFD_CLOEXEC, 0);
        assert_eq!(result, code::EBADF.to_errno());
    }

    #[test]
    fn test_mount_invalid_params() {
        // Test with invalid target path
        let result = mount(
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
            0,
            core::ptr::null(),
        );
        assert_eq!(result, code::EINVAL.to_errno());
    }

    #[test]
    fn test_getdents_current_dir() {
        let dir = open(c".".as_ptr() as *const c_char, libc::O_RDONLY, 0o755);
        assert!(dir > 0);

        let mut buf = [0u8; 512];
        // Print return value of each readdir call
        let len = getdents(dir, buf.as_mut_ptr(), buf.len());
        assert!(len > 0);
        let mut next_entry = 0;
        while next_entry < len as usize {
            let entry = unsafe { Dirent::from_buf_ref(&buf[next_entry..]) };
            if entry.type_() == DirentType::Dir {
                #[cfg(not(use_defmt))]
                println!(
                    "[VFS Test DirectoryTree]: Found directory: {} {} {}",
                    entry.ino(),
                    entry.off(),
                    entry.name().unwrap().to_string_lossy()
                );
                #[cfg(use_defmt)]
                println!(
                    "[VFS Test DirectoryTree]: Found directory: {} {} {}",
                    entry.ino(),
                    entry.off(),
                    defmt::Display2Format(&entry.name().unwrap().to_string_lossy())
                );
            } else {
                #[cfg(not(use_defmt))]
                println!(
                    "[VFS Test DirectoryTree]: Found file: {} {} {}",
                    entry.ino(),
                    entry.off(),
                    entry.name().unwrap().to_string_lossy()
                );
                #[cfg(use_defmt)]
                println!(
                    "[VFS Test DirectoryTree]: Found file: {} {} {}",
                    entry.ino(),
                    entry.off(),
                    defmt::Display2Format(&entry.name().unwrap().to_string_lossy())
                );
            }
            next_entry += entry.reclen() as usize;
        }

        // Close directory
        close(dir);
    }

    #[test]
    fn test_getdents_parent_dir() {
        let dir = open(c"..".as_ptr() as *const c_char, libc::O_RDONLY, 0o755);
        assert!(dir > 0);

        let mut buf = [0u8; 512];
        // Print return value of each readdir call
        let len = getdents(dir, buf.as_mut_ptr(), buf.len());
        assert!(len > 0);
        let mut next_entry = 0;
        while next_entry < len as usize {
            let entry = unsafe { Dirent::from_buf_ref(&buf[next_entry..]) };
            if entry.type_() == DirentType::Dir {
                #[cfg(not(use_defmt))]
                println!(
                    "[VFS Test DirectoryTree]: Found directory: {} {} {}",
                    entry.ino(),
                    entry.off(),
                    entry.name().unwrap().to_string_lossy()
                );
                #[cfg(use_defmt)]
                println!(
                    "[VFS Test DirectoryTree]: Found directory: {} {} {}",
                    entry.ino(),
                    entry.off(),
                    defmt::Display2Format(&entry.name().unwrap().to_string_lossy())
                );
            } else {
                #[cfg(not(use_defmt))]
                println!(
                    "[VFS Test DirectoryTree]: Found file: {} {} {}",
                    entry.ino(),
                    entry.off(),
                    entry.name().unwrap().to_string_lossy()
                );
                #[cfg(use_defmt)]
                println!(
                    "[VFS Test DirectoryTree]: Found file: {} {} {}",
                    entry.ino(),
                    entry.off(),
                    defmt::Display2Format(&entry.name().unwrap().to_string_lossy())
                );
            }
            next_entry += entry.reclen() as usize;
        }

        // Close directory
        close(dir);
    }

    #[test]
    fn test_chdir() {
        let result = mkdir(TEST_DIR, 0o755);
        assert_eq!(result, code::EOK.to_errno());

        let result = chdir(TEST_DIR);
        assert_eq!(result, code::EOK.to_errno());
        let mut buf = [0u8; 256];
        let result = getcwd(buf.as_mut_ptr() as *mut c_char, buf.len());
        assert!(result > 0);
        unsafe {
            let path = CStr::from_ptr(buf.as_ptr() as *const c_char);
            assert_eq!(path, CStr::from_ptr(TEST_DIR));
        }

        // A path that does not resolve is `ENOENT`, not `EINVAL`: a caller
        // telling "no such directory" apart from "bad argument" is exactly what
        // a shell's `cd` does with the answer.
        let result = chdir(TEST_SUB_DIR);
        assert_eq!(result, code::ENOENT.to_errno());

        // A path that resolves to something other than a directory is
        // `ENOTDIR`. `set_working_dir` takes any node, so without the type
        // check `cd file` would succeed and every later relative lookup would
        // fail with the same `ENOTDIR` against the wrong call.
        let fd = open(TEST_PATH, libc::O_CREAT | libc::O_WRONLY, 0o644);
        assert!(fd > 0);
        let result = chdir(TEST_PATH);
        assert_eq!(result, code::ENOTDIR.to_errno());
        assert_eq!(close(fd), code::EOK.to_errno());
        assert_eq!(unlink(TEST_PATH), code::EOK.to_errno());

        let result = rmdir(TEST_DIR);
        assert_eq!(result, code::EOK.to_errno());

        let result = chdir(ROOT_DIR);
        assert_eq!(result, code::EOK.to_errno());
    }

    #[test]
    fn test_truncate_invalid_params() {
        // Test with null path
        let result = truncate(core::ptr::null(), 100);
        assert_eq!(result, code::EINVAL.to_errno());

        // Test with non-existent path
        let result = truncate(TEST_PATH, 100);
        assert_eq!(result, code::EINVAL.to_errno());
    }

    #[test]
    fn test_truncate_file() {
        // Create directory and file
        let result = mkdir(TEST_DIR, 0o755);
        assert_eq!(result, code::EOK.to_errno());

        let fd = open(TEST_PATH, libc::O_CREAT | libc::O_WRONLY, 0o644);
        assert!(fd > 0);

        // Write some data to file
        let test_data = b"Hello, World!";
        let write_result = write(fd, test_data.as_ptr(), test_data.len());
        assert_eq!(write_result, test_data.len() as isize);

        // Close file
        let result = close(fd);
        assert_eq!(result, code::EOK.to_errno());

        // Test truncate to smaller size
        let result = truncate(TEST_PATH, 5);
        assert_eq!(result, code::EOK.to_errno());

        // Open file and read to verify truncation
        let fd = open(TEST_PATH, libc::O_RDONLY, 0o644);
        assert!(fd > 0);

        let mut buffer = [0u8; 20];
        let read_result = read(fd, buffer.as_mut_ptr(), buffer.len());
        assert_eq!(read_result, 5);

        // Verify content is truncated
        assert_eq!(&buffer[0..5], b"Hello");

        // Close file
        let result = close(fd);
        assert_eq!(result, code::EOK.to_errno());

        // Test truncate to larger size
        let result = truncate(TEST_PATH, 20);
        assert_eq!(result, code::EOK.to_errno());

        // Open file and read to verify expansion
        let fd = open(TEST_PATH, libc::O_RDONLY, 0o644);
        assert!(fd > 0);

        let mut buffer = [0u8; 25];
        let read_result = read(fd, buffer.as_mut_ptr(), buffer.len());
        assert_eq!(read_result, 20);

        // Verify original content is preserved, rest is zero-filled
        assert_eq!(&buffer[0..5], b"Hello");
        assert_eq!(&buffer[5..20], &[0u8; 15]);

        // Close file
        let result = close(fd);
        assert_eq!(result, code::EOK.to_errno());

        // Cleanup
        let result = unlink(TEST_PATH);
        assert_eq!(result, code::EOK.to_errno());

        let result = rmdir(TEST_DIR);
        assert_eq!(result, code::EOK.to_errno());
    }

    #[test]
    fn test_ftruncate_invalid_params() {
        // Test with invalid file descriptor
        let result = ftruncate(-1, 100);
        assert_eq!(result, code::EBADF.to_errno());

        let result = ftruncate(1000, 100);
        assert_eq!(result, code::EBADF.to_errno());
    }

    #[test]
    fn test_ftruncate_file() {
        // Create directory and file
        let result = mkdir(TEST_DIR, 0o755);
        assert_eq!(result, code::EOK.to_errno());

        let fd = open(TEST_PATH, libc::O_CREAT | libc::O_RDWR, 0o644);
        assert!(fd > 0);

        // Write some data to file
        let test_data = b"Hello, World!";
        let write_result = write(fd, test_data.as_ptr(), test_data.len());
        assert_eq!(write_result, test_data.len() as isize);

        // Test ftruncate to smaller size
        let result = ftruncate(fd, 5);
        assert_eq!(result, code::EOK.to_errno());

        // Seek to beginning and read to verify truncation
        let seek_result = lseek(fd, 0, libc::SEEK_SET);
        assert_eq!(seek_result, 0);

        let mut buffer = [0u8; 20];
        let read_result = read(fd, buffer.as_mut_ptr(), buffer.len());
        assert_eq!(read_result, 5);

        // Verify content is truncated
        assert_eq!(&buffer[0..5], b"Hello");

        // Test ftruncate to larger size
        let result = ftruncate(fd, 20);
        assert_eq!(result, code::EOK.to_errno());

        // Seek to beginning and read to verify expansion
        let seek_result = lseek(fd, 0, libc::SEEK_SET);
        assert_eq!(seek_result, 0);

        let mut buffer = [0u8; 25];
        let read_result = read(fd, buffer.as_mut_ptr(), buffer.len());
        assert_eq!(read_result, 20);

        // Verify original content is preserved, rest is zero-filled
        assert_eq!(&buffer[0..5], b"Hello");
        assert_eq!(&buffer[5..20], &[0u8; 15]);

        // Close file
        let result = close(fd);
        assert_eq!(result, code::EOK.to_errno());

        // Cleanup
        let result = unlink(TEST_PATH);
        assert_eq!(result, code::EOK.to_errno());

        let result = rmdir(TEST_DIR);
        assert_eq!(result, code::EOK.to_errno());
    }

    #[test]
    fn test_truncate_directory() {
        // Create directory
        let result = mkdir(TEST_DIR, 0o755);
        assert_eq!(result, code::EOK.to_errno());

        // Try to truncate directory (should fail)
        let result = truncate(TEST_DIR, 100);
        assert_eq!(result, code::EISDIR.to_errno());

        // Cleanup
        let result = rmdir(TEST_DIR);
        assert_eq!(result, code::EOK.to_errno());
    }

    #[test]
    fn test_pread_pwrite_leave_offset_unchanged() {
        let result = mkdir(TEST_DIR, 0o755);
        assert_eq!(result, code::EOK.to_errno());

        let fd = open(TEST_PATH, libc::O_CREAT | libc::O_RDWR, 0o644);
        assert!(fd > 0);

        let data = b"abcdef";
        let written = write(fd, data.as_ptr(), data.len());
        assert_eq!(written, data.len() as isize);
        // The sequential write leaves the shared offset at end of file.
        assert_eq!(lseek(fd, 0, libc::SEEK_CUR), 6);

        // pread reads at an explicit offset and does not move the cursor.
        let mut buf = [0u8; 4];
        let n = pread(fd, buf.as_mut_ptr(), 4, 2);
        assert_eq!(n, 4);
        assert_eq!(&buf, b"cdef");
        assert_eq!(lseek(fd, 0, libc::SEEK_CUR), 6);

        // pwrite writes at an explicit offset and does not move the cursor.
        let n = pwrite(fd, b"XY".as_ptr(), 2, 3);
        assert_eq!(n, 2);
        assert_eq!(lseek(fd, 0, libc::SEEK_CUR), 6);

        let mut all = [0u8; 8];
        let n = pread(fd, all.as_mut_ptr(), 8, 0);
        assert_eq!(n, 6);
        assert_eq!(&all[..6], b"abcXYf");
        // A read that starts at or past EOF returns 0.
        assert_eq!(pread(fd, all.as_mut_ptr(), 8, 6), 0);
        assert_eq!(pread(fd, all.as_mut_ptr(), 8, 100), 0);
        // Short read at the tail returns only the available bytes.
        let mut tail = [0u8; 8];
        assert_eq!(pread(fd, tail.as_mut_ptr(), 8, 4), 2);
        assert_eq!(&tail[..2], b"Yf");

        // Argument validation.
        assert_eq!(pread(fd, all.as_mut_ptr(), 8, -1), -libc::EINVAL as isize);
        assert_eq!(pwrite(fd, b"Z".as_ptr(), 1, -1), -libc::EINVAL as isize);
        assert_eq!(
            pread(fd, core::ptr::null_mut(), 1, 0),
            -libc::EINVAL as isize
        );
        assert_eq!(pwrite(fd, core::ptr::null(), 1, 0), -libc::EINVAL as isize);
        assert_eq!(pread(fd, all.as_mut_ptr(), 0, 0), 0);
        assert_eq!(pwrite(fd, b"Z".as_ptr(), 0, 0), 0);
        assert_eq!(
            pread(1000, all.as_mut_ptr(), 1, 0),
            code::EBADF.to_errno() as isize
        );
        assert_eq!(
            pwrite(1000, b"Z".as_ptr(), 1, 0),
            code::EBADF.to_errno() as isize
        );

        // A read-only descriptor cannot be pwrite'd.
        let ro_fd = open(TEST_PATH, libc::O_RDONLY, 0o644);
        assert!(ro_fd > 0);
        assert_eq!(
            pwrite(ro_fd, b"Z".as_ptr(), 1, 0),
            code::EACCES.to_errno() as isize
        );
        assert_eq!(close(ro_fd), code::EOK.to_errno());

        assert_eq!(close(fd), code::EOK.to_errno());
        assert_eq!(unlink(TEST_PATH), code::EOK.to_errno());
        assert_eq!(rmdir(TEST_DIR), code::EOK.to_errno());
    }

    #[test]
    fn test_pipe2_roundtrip_eof_and_errors() {
        let mut fds = [-1 as c_int; 2];
        // Invalid flag bits are rejected before any descriptor is installed.
        assert_eq!(pipe2(fds.as_mut_ptr(), 0x1), -libc::EINVAL);
        assert_eq!(pipe2(core::ptr::null_mut(), 0), -libc::EFAULT);

        // A unit test runs in a kernel thread without a user address space, so
        // the pair comes from the kernel entry instead of the syscall's user
        // copy; `pipe2` above still covers the argument and pointer verdicts.
        let [read_fd, write_fd] =
            crate::vfs::pipe::alloc_pipe(libc::O_NONBLOCK).expect("pipe pair");
        assert!(read_fd >= 3 && write_fd >= 3 && read_fd != write_fd);

        // Empty non-blocking reads report EAGAIN while a writer exists.
        let mut buf = [0u8; 8];
        assert_eq!(read(read_fd, buf.as_mut_ptr(), 8), -libc::EAGAIN as isize);

        let msg = b"hello pipe";
        assert_eq!(write(write_fd, msg.as_ptr(), msg.len()), msg.len() as isize);
        assert_eq!(read(read_fd, buf.as_mut_ptr(), 8), 8);
        assert_eq!(&buf, b"hello pi");
        assert_eq!(read(read_fd, buf.as_mut_ptr(), 8), 2);
        assert_eq!(&buf[..2], b"pe");
        assert_eq!(read(read_fd, buf.as_mut_ptr(), 8), -libc::EAGAIN as isize);

        // Pipes cannot seek.
        assert_eq!(lseek(read_fd, 0, libc::SEEK_SET), -libc::ESPIPE as i64);

        // Once the last write end closes, buffered data stays readable and a
        // drained pipe reports end of file.
        assert_eq!(write(write_fd, b"!".as_ptr(), 1), 1);
        assert_eq!(close(write_fd), 0);
        assert_eq!(read(read_fd, buf.as_mut_ptr(), 8), 1);
        assert_eq!(&buf[..1], b"!");
        assert_eq!(read(read_fd, buf.as_mut_ptr(), 8), 0);
        // Writing to a pipe with no readers fails with EPIPE.
        assert_eq!(close(read_fd), 0);

        let [read_fd, write_fd] = crate::vfs::pipe::alloc_pipe(0).expect("pipe pair");
        assert_eq!(close(read_fd), 0);
        assert_eq!(write(write_fd, b"x".as_ptr(), 1), -libc::EPIPE as isize);
        assert_eq!(close(write_fd), 0);
    }

    #[test]
    fn test_ftruncate_readonly_file() {
        // Create directory and file
        let result = mkdir(TEST_DIR, 0o755);
        assert_eq!(result, code::EOK.to_errno());

        let fd = open(TEST_PATH, libc::O_CREAT | libc::O_WRONLY, 0o644);
        assert!(fd > 0);

        // Write some data
        let test_data = b"Hello, World!";
        let write_result = write(fd, test_data.as_ptr(), test_data.len());
        assert_eq!(write_result, test_data.len() as isize);

        // Close file
        let result = close(fd);
        assert_eq!(result, code::EOK.to_errno());

        // Open file as read-only
        let fd = open(TEST_PATH, libc::O_RDONLY, 0o644);
        assert!(fd > 0);

        // Try to truncate read-only file (should fail)
        let result = ftruncate(fd, 5);
        assert_eq!(result, code::EACCES.to_errno());

        // Close file
        let result = close(fd);
        assert_eq!(result, code::EOK.to_errno());

        // Cleanup
        let result = unlink(TEST_PATH);
        assert_eq!(result, code::EOK.to_errno());

        let result = rmdir(TEST_DIR);
        assert_eq!(result, code::EOK.to_errno());
    }
}
