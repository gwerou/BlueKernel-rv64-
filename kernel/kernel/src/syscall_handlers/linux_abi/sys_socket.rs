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

use crate::syscall_handlers::Context;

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
        return net::socket(domain, type_, protocol) as isize;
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
        return net::bind(fd, addr as *const libc::sockaddr, len) as isize;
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
        return net::connect(fd, addr as *const libc::sockaddr, len) as isize;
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
        return net::listen(fd, backlog) as isize;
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
        return net::accept(fd, addr as *mut libc::sockaddr, len as *mut u32) as isize;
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
        return net::sendto(
            fd,
            buf as *const core::ffi::c_void,
            len,
            flags,
            addr as *const libc::sockaddr,
            addrlen,
        );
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
        return net::recvfrom(
            fd,
            buf as *mut core::ffi::c_void,
            len,
            flags,
            addr as *mut libc::sockaddr,
            addrlen as *mut u32,
        );
    }
    #[cfg(not(enable_net))]
    {
        let _ = (fd, buf, len, flags, addr, addrlen);
        net_unavailable()
    }
}

/// `shutdown(fd, how)`.
pub fn do_shutdown(fd: i32, how: i32) -> isize {
    #[cfg(enable_vfs)]
    if let Some(rc) = vfs::unix_shutdown(fd, how) {
        return rc as isize;
    }
    #[cfg(enable_net)]
    {
        return net::shutdown(fd, how) as isize;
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
        return net::sendmsg(fd, msg as *const libc::msghdr, flags);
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
        return net::recvmsg(fd, msg as *mut libc::msghdr, flags);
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
