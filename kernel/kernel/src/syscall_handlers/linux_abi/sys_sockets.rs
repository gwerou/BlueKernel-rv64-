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

//! The socket family on the Linux ABI.
//!
//! Local `AF_UNIX` sockets already live in the VFS, and their entry points
//! stage user buffers through the calling process's page table (`read_user` /
//! `copy_to_user`), so they accept the raw Linux user pointers directly. A
//! socket that is not local (or a domain the VFS does not own) falls through
//! to the network stack, exactly like the native table.
//!
//! `send`/`recv` have no numbers on Linux — a C library speaks `sendto` /
//! `recvfrom` with a null address — so both are registered here and fall back
//! to the connected local socket when the address is absent.

use crate::{mm::user_access, syscall_handlers::Context};

/// Largest socket option payload either direction stages: sixteen bytes for a
/// `timeval`, four for the integer options, with room to spare.
const SOCKOPT_MAX: usize = 64;

#[cfg(enable_vfs)]
use crate::vfs::syscalls as vfs;

#[cfg(enable_net)]
use crate::net::syscalls as net;

#[inline]
fn net_unavailable() -> isize {
    -libc::ENOTSUP as isize
}

/// `socket(domain, type, protocol)`.
pub fn do_socket(domain: i32, type_: i32, protocol: i32) -> isize {
    #[cfg(enable_vfs)]
    if let Some(fd) = vfs::unix_socket(domain, type_, protocol) {
        return fd as isize;
    }
    #[cfg(enable_net)]
    {
        net::socket(domain, type_, protocol) as isize
    }
    #[cfg(not(enable_net))]
    {
        let _ = (domain, type_, protocol);
        net_unavailable()
    }
}

/// `socketpair(domain, type, protocol, fds)`.
pub fn do_socketpair(domain: i32, type_: i32, protocol: i32, fds: usize) -> isize {
    #[cfg(enable_vfs)]
    {
        crate::vfs::unix_socket::socketpair(fds as *mut i32, domain, type_, protocol) as isize
    }
    #[cfg(not(enable_vfs))]
    {
        let _ = (domain, type_, protocol, fds);
        net_unavailable()
    }
}

/// `bind(fd, addr, len)`.
pub fn do_bind(fd: i32, addr: usize, len: u32) -> isize {
    #[cfg(enable_vfs)]
    if let Some(rc) = vfs::unix_bind(fd, addr as *const u8, len as usize) {
        return rc as isize;
    }
    #[cfg(enable_net)]
    {
        net::bind(fd, addr as *const libc::sockaddr, len) as isize
    }
    #[cfg(not(enable_net))]
    {
        let _ = (fd, addr, len);
        net_unavailable()
    }
}

/// `connect(fd, addr, len)`.
pub fn do_connect(fd: i32, addr: usize, len: u32) -> isize {
    #[cfg(enable_vfs)]
    if let Some(rc) = vfs::unix_connect(fd, addr as *const u8, len as usize) {
        return rc as isize;
    }
    #[cfg(enable_net)]
    {
        net::connect(fd, addr as *const libc::sockaddr, len) as isize
    }
    #[cfg(not(enable_net))]
    {
        let _ = (fd, addr, len);
        net_unavailable()
    }
}

/// `listen(fd, backlog)`.
pub fn do_listen(fd: i32, backlog: i32) -> isize {
    #[cfg(enable_vfs)]
    if let Some(rc) = vfs::unix_listen(fd, backlog) {
        return rc as isize;
    }
    #[cfg(enable_net)]
    {
        net::listen(fd, backlog) as isize
    }
    #[cfg(not(enable_net))]
    {
        let _ = (fd, backlog);
        net_unavailable()
    }
}

/// `accept(fd, addr, len)`.
pub fn do_accept(fd: i32, addr: usize, len: usize) -> isize {
    #[cfg(enable_vfs)]
    if let Some(new_fd) = vfs::unix_accept(fd, addr as *mut u8, len as *mut u32) {
        return new_fd as isize;
    }
    #[cfg(enable_net)]
    {
        net::accept(fd, addr as *mut libc::sockaddr, len as *mut u32) as isize
    }
    #[cfg(not(enable_net))]
    {
        let _ = (fd, addr, len);
        net_unavailable()
    }
}

/// `sendto(fd, buf, len, flags, addr, addrlen)`.
pub fn do_sendto(fd: i32, buf: usize, len: usize, flags: i32, addr: usize, addrlen: u32) -> isize {
    #[cfg(enable_vfs)]
    if addr == 0
        && let Some(sent) = vfs::send_local(fd, buf as *const u8, len, flags)
    {
        return sent;
    }
    #[cfg(enable_net)]
    {
        net::sendto(
            fd,
            buf as *const core::ffi::c_void,
            len,
            flags,
            addr as *const libc::sockaddr,
            addrlen,
        )
    }
    #[cfg(not(enable_net))]
    {
        let _ = (fd, buf, len, flags, addr, addrlen);
        net_unavailable()
    }
}

/// `recvfrom(fd, buf, len, flags, addr, addrlen)`.
pub fn do_recvfrom(
    fd: i32,
    buf: usize,
    len: usize,
    flags: i32,
    addr: usize,
    addrlen: usize,
) -> isize {
    #[cfg(enable_vfs)]
    if addr == 0
        && let Some(got) = vfs::recv_local(fd, buf as *mut u8, len, flags)
    {
        return got;
    }
    #[cfg(enable_net)]
    {
        net::recvfrom(
            fd,
            buf as *mut core::ffi::c_void,
            len,
            flags,
            addr as *mut libc::sockaddr,
            addrlen as *mut u32,
        )
    }
    #[cfg(not(enable_net))]
    {
        let _ = (fd, buf, len, flags, addr, addrlen);
        net_unavailable()
    }
}

/// `setsockopt(fd, level, option_name, option_value, option_len)`.
///
/// The option value lives in the caller's memory, so it is copied into a
/// small kernel buffer first; both the local-socket handler and the network
/// stack then read an ordinary kernel pointer. A network option that the
/// stack declines with `ENOPROTOOPT` but that is safe to honour as a no-op
/// (`SO_REUSEADDR`, `SO_REUSEPORT`) is accepted once the descriptor is known
/// to be a live socket.
pub fn do_setsockopt(
    fd: i32,
    level: i32,
    option_name: i32,
    option_value: usize,
    option_len: u32,
) -> isize {
    let len = option_len as usize;
    if len > SOCKOPT_MAX {
        return -libc::EINVAL as isize;
    }
    if len != 0 && option_value == 0 {
        return -libc::EFAULT as isize;
    }
    let mut staged = [0u8; SOCKOPT_MAX];
    if len != 0 {
        let root = match user_access::current_root() {
            Ok(root) => root,
            Err(e) => return e.to_errno() as isize,
        };
        if let Err(e) = user_access::copy_from_user(root, &mut staged[..len], option_value) {
            return e.to_errno() as isize;
        }
    }
    #[cfg(enable_vfs)]
    if let Some(rc) = vfs::unix_setsockopt(fd, level, option_name, staged.as_ptr(), len) {
        return rc as isize;
    }
    #[cfg(enable_net)]
    {
        let rc = net::setsockopt(
            fd,
            level,
            option_name,
            staged.as_ptr() as *const core::ffi::c_void,
            option_len,
        );
        const SOL_SOCKET: i32 = 1;
        const SO_REUSEADDR: i32 = 2;
        const SO_REUSEPORT: i32 = 15;
        if rc == -libc::ENOPROTOOPT
            && level == SOL_SOCKET
            && (option_name == SO_REUSEADDR || option_name == SO_REUSEPORT)
        {
            return 0;
        }
        rc as isize
    }
    #[cfg(not(enable_net))]
    {
        let _ = (fd, level, option_name);
        net_unavailable()
    }
}

/// `getsockopt(fd, level, option_name, option_value, option_len)`.
///
/// Both the option value and its length are in caller memory in both
/// directions: the length is read in, caps the copy, and the value plus the
/// updated length are copied back only when the call succeeded. The network
/// stack reports an unsupported option as bare `-1`, which becomes
/// `ENOPROTOOPT` here instead of leaving an unrelated errno in place.
pub fn do_getsockopt(
    fd: i32,
    level: i32,
    option_name: i32,
    option_value: usize,
    option_len: usize,
) -> isize {
    if option_value == 0 || option_len == 0 {
        return -libc::EFAULT as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let mut len_bytes = [0u8; core::mem::size_of::<u32>()];
    if let Err(e) = user_access::copy_from_user(root, &mut len_bytes, option_len) {
        return e.to_errno() as isize;
    }
    let capacity = u32::from_ne_bytes(len_bytes) as usize;
    let staged_len = capacity.min(SOCKOPT_MAX);
    let mut staged = [0u8; SOCKOPT_MAX];
    let mut out_len = staged_len;
    let mut rc;
    #[cfg(enable_vfs)]
    {
        if let Some(local) =
            vfs::unix_getsockopt(fd, level, option_name, staged.as_mut_ptr(), &mut out_len)
        {
            rc = local as isize;
        } else {
            rc = net_getsockopt(fd, level, option_name, staged.as_mut_ptr(), &mut out_len);
        }
    }
    #[cfg(not(enable_vfs))]
    {
        rc = net_getsockopt(fd, level, option_name, staged.as_mut_ptr(), &mut out_len);
    }
    if rc != 0 {
        return rc;
    }
    let written = out_len.min(staged_len);
    if let Err(e) = user_access::copy_to_user(root, option_value, &staged[..written]) {
        return e.to_errno() as isize;
    }
    let new_len = (out_len as u32).to_ne_bytes();
    if let Err(e) = user_access::copy_to_user(root, option_len, &new_len) {
        return e.to_errno() as isize;
    }
    0
}

#[cfg(enable_net)]
fn net_getsockopt(fd: i32, level: i32, option_name: i32, value: *mut u8, len: &mut usize) -> isize {
    let mut socklen = *len as libc::socklen_t;
    let rc = net::getsockopt(
        fd,
        level,
        option_name,
        value as *mut core::ffi::c_void,
        &mut socklen as *mut libc::socklen_t,
    );
    if rc == 0 {
        *len = socklen as usize;
        0
    } else if rc == -1 {
        -libc::ENOPROTOOPT as isize
    } else {
        rc as isize
    }
}

#[cfg(not(enable_net))]
fn net_getsockopt(
    _fd: i32,
    _level: i32,
    _option_name: i32,
    _value: *mut u8,
    _len: &mut usize,
) -> isize {
    net_unavailable()
}

/// `shutdown(fd, how)`.
pub fn do_shutdown(fd: i32, how: i32) -> isize {
    #[cfg(enable_vfs)]
    if let Some(rc) = vfs::unix_shutdown(fd, how) {
        return rc as isize;
    }
    #[cfg(enable_net)]
    {
        net::shutdown(fd, how) as isize
    }
    #[cfg(not(enable_net))]
    {
        let _ = (fd, how);
        net_unavailable()
    }
}

/// `sendmsg(fd, msg, flags)`.
pub fn do_sendmsg(fd: i32, msg: usize, flags: i32) -> isize {
    #[cfg(enable_vfs)]
    if let Some(sent) = vfs::sendmsg_local(fd, msg as *const libc::msghdr, flags) {
        return sent;
    }
    #[cfg(enable_net)]
    {
        net::sendmsg(fd, msg as *const libc::msghdr, flags)
    }
    #[cfg(not(enable_net))]
    {
        let _ = (fd, msg, flags);
        net_unavailable()
    }
}

/// `recvmsg(fd, msg, flags)`.
pub fn do_recvmsg(fd: i32, msg: usize, flags: i32) -> isize {
    #[cfg(enable_vfs)]
    if let Some(got) = vfs::recvmsg_local(fd, msg as *mut libc::msghdr, flags) {
        return got;
    }
    #[cfg(enable_net)]
    {
        net::recvmsg(fd, msg as *mut libc::msghdr, flags)
    }
    #[cfg(not(enable_net))]
    {
        let _ = (fd, msg, flags);
        net_unavailable()
    }
}

pub(crate) mod sys_socket {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, domain, i32);
        map_args!(ctx.args, 1, type_, i32);
        map_args!(ctx.args, 2, protocol, i32);
        super::do_socket(domain, type_, protocol) as usize
    }
}

pub(crate) mod sys_socketpair {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, domain, i32);
        map_args!(ctx.args, 1, type_, i32);
        map_args!(ctx.args, 2, protocol, i32);
        map_args!(ctx.args, 3, fds, usize);
        super::do_socketpair(domain, type_, protocol, fds) as usize
    }
}

pub(crate) mod sys_bind {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, addr, usize);
        map_args!(ctx.args, 2, len, u32);
        super::do_bind(fd, addr, len) as usize
    }
}

pub(crate) mod sys_connect {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, addr, usize);
        map_args!(ctx.args, 2, len, u32);
        super::do_connect(fd, addr, len) as usize
    }
}

pub(crate) mod sys_listen {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, backlog, i32);
        super::do_listen(fd, backlog) as usize
    }
}

pub(crate) mod sys_accept {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, addr, usize);
        map_args!(ctx.args, 2, len, usize);
        super::do_accept(fd, addr, len) as usize
    }
}

pub(crate) mod sys_sendto {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, buf, usize);
        map_args!(ctx.args, 2, len, usize);
        map_args!(ctx.args, 3, flags, i32);
        map_args!(ctx.args, 4, addr, usize);
        map_args!(ctx.args, 5, addrlen, u32);
        super::do_sendto(fd, buf, len, flags, addr, addrlen) as usize
    }
}

pub(crate) mod sys_recvfrom {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, buf, usize);
        map_args!(ctx.args, 2, len, usize);
        map_args!(ctx.args, 3, flags, i32);
        map_args!(ctx.args, 4, addr, usize);
        map_args!(ctx.args, 5, addrlen, usize);
        super::do_recvfrom(fd, buf, len, flags, addr, addrlen) as usize
    }
}

pub(crate) mod sys_setsockopt {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, level, i32);
        map_args!(ctx.args, 2, option_name, i32);
        map_args!(ctx.args, 3, option_value, usize);
        map_args!(ctx.args, 4, option_len, u32);
        super::do_setsockopt(fd, level, option_name, option_value, option_len) as usize
    }
}

pub(crate) mod sys_getsockopt {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, level, i32);
        map_args!(ctx.args, 2, option_name, i32);
        map_args!(ctx.args, 3, option_value, usize);
        map_args!(ctx.args, 4, option_len, usize);
        super::do_getsockopt(fd, level, option_name, option_value, option_len) as usize
    }
}

pub(crate) mod sys_shutdown {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, how, i32);
        super::do_shutdown(fd, how) as usize
    }
}

pub(crate) mod sys_sendmsg {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, msg, usize);
        map_args!(ctx.args, 2, flags, i32);
        super::do_sendmsg(fd, msg, flags) as usize
    }
}

pub(crate) mod sys_recvmsg {
    use super::*;
    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, msg, usize);
        map_args!(ctx.args, 2, flags, i32);
        super::do_recvmsg(fd, msg, flags) as usize
    }
}
