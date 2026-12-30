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

//! `statfs(2)`, `fstatfs(2)`, `umask(2)` and `sysinfo(2)` on the Linux table.
//!
//! These four share a shape: the first three are the filesystem's account of
//! itself, and the last is the machine's. Each one already had a native
//! counterpart or the kernel-side data behind it — `statfs` has served the
//! native table for a while, the process's `FsEnv` is where a working directory
//! lives and now holds the mask beside it, and the allocator answers how much
//! memory there is. What the Linux table lacked was the numbers and the
//! transport: these handlers differ from the native ones only in that they read
//! and write the caller's memory through [`crate::mm::user_access`].
//!
//! The `statfs` layout the VFS fills is the same one Linux's riscv64 ABI
//! defines — the kernel's own `Statfs` is asserted equal in size to
//! `libc::statfs`, and this crate's `libc` is the Linux/glibc riscv64 one — so
//! the struct is moved, not re-rendered.
//!
//! `umask(2)` is the one that changes behaviour rather than reporting it: the
//! mask is applied where a Linux caller creates something — `openat` with
//! `O_CREAT` and `mkdirat` — and nowhere else. The native table has no `umask`
//! and its callers never set one, so leaving those paths alone keeps every
//! BlueOS-built program byte for byte the file it was before.

use crate::{
    error,
    mm::user_access,
    syscall_handlers::{
        linux_abi::sys_path::{self, AT_FDCWD},
        Context,
    },
    vfs::syscalls::Statfs,
};
use core::mem::size_of;

/// The bits of a creation mode that a mask can clear: `rwxrwxrwx`. Set-uid,
/// set-gid and the sticky bit are not the mask's business on Linux either.
const PERMISSION_BITS: usize = 0o777;

/// The current process's mask, as a `usize` ready to be applied to a mode.
pub(super) fn current_umask() -> usize {
    match crate::process::current_process() {
        Some(process) => process.fs_env().mask() as usize,
        // A kernel thread has no process and therefore no mask; nothing is
        // hidden from it.
        None => 0,
    }
}

/// Clear from `mode` every permission bit `mask` forbids.
///
/// Only permission bits are the mask's to clear: a set-uid bit the caller asked
/// for survives a `umask 022`, exactly as it does on Linux.
pub(super) fn mask_mode(mode: usize, mask: u16) -> usize {
    mode & !(mask as usize & PERMISSION_BITS)
}

/// Clear from `mode` every bit the process's mask forbids.
pub(super) fn apply_umask(mode: usize) -> usize {
    mask_mode(mode, current_umask() as u16)
}

/// Stage `info` into `buf` in the caller's memory.
fn write_out(buf: usize, info: &Statfs) -> isize {
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    // SAFETY: `info` is a live `Statfs` and the view is exactly its bytes.
    let bytes = unsafe {
        core::slice::from_raw_parts(info as *const Statfs as *const u8, size_of::<Statfs>())
    };
    match user_access::copy_to_user(root, buf, bytes) {
        Ok(()) => 0,
        Err(e) => e.to_errno() as isize,
    }
}

/// `statfs(2)`: the filesystem holding `path`.
pub fn do_statfs(path: usize, buf: usize) -> isize {
    if buf == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let (buffer, _len) = match sys_path::read_user_path(AT_FDCWD, path) {
        Ok(path) => path,
        Err(errno) => return errno,
    };
    let mut info = Statfs::default();
    let ret = super::super::vfs_syscalls::statfs(
        buffer.as_ptr() as *const libc::c_char,
        &mut info as *mut Statfs,
    );
    if ret < 0 {
        return ret as isize;
    }
    write_out(buf, &info)
}

/// `fstatfs(2)`: the filesystem holding an open descriptor.
pub fn do_fstatfs(fd: i32, buf: usize) -> isize {
    if buf == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let mut info = Statfs::default();
    let ret = super::super::vfs_syscalls::fstatfs(fd, &mut info as *mut Statfs);
    if ret < 0 {
        return ret as isize;
    }
    write_out(buf, &info)
}

/// `umask(2)`: set the creation mask, answering the one that was in force.
pub fn do_umask(mask: usize) -> isize {
    let Some(process) = crate::process::current_process() else {
        return error::code::ESRCH.to_errno() as isize;
    };
    process.fs_env().swap_mask(mask as u16) as isize
}

/// `struct sysinfo`, asm-generic LP64 layout: eight-byte longs, and the two
/// sixteen-bit counters between `freeswap` and `totalhigh`.
/// 112 bytes: the eight-byte fields up to `freeswap`, the two sixteen-bit
/// counters, then `totalhigh` realigned to eight, and the tail padded up to the
/// struct's own alignment after `mem_unit`. The `char _f[]` Linux declares at
/// the end is empty on LP64, which is why `self.mem_unit + 4` is where the
/// tail padding starts rather than a field.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Sysinfo {
    pub uptime: i64,
    pub loads: [u64; 3],
    pub totalram: u64,
    pub freeram: u64,
    pub sharedram: u64,
    pub bufferram: u64,
    pub totalswap: u64,
    pub freeswap: u64,
    pub procs: u16,
    pub pad: u16,
    pub totalhigh: u64,
    pub freehigh: u64,
    pub mem_unit: u32,
}

/// `sysinfo(2)`: uptime, memory and the process count, from the kernel's own
/// numbers. `mem_unit` stays one so every size field is in bytes.
pub fn do_sysinfo(buf: usize) -> isize {
    if buf == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    let memory = crate::allocator::memory_info();
    let info = Sysinfo {
        uptime: crate::time::now().as_secs() as i64,
        totalram: memory.total as u64,
        freeram: memory.total.saturating_sub(memory.used) as u64,
        procs: crate::process::process_count() as u16,
        mem_unit: 1,
        ..Sysinfo::default()
    };
    // SAFETY: `info` is a live `Sysinfo` and the view is its own bytes.
    let bytes = unsafe {
        core::slice::from_raw_parts(&info as *const Sysinfo as *const u8, size_of::<Sysinfo>())
    };
    match user_access::copy_to_user(root, buf, bytes) {
        Ok(()) => 0,
        Err(e) => e.to_errno() as isize,
    }
}

// One module per number.

pub(crate) mod sys_statfs {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, path, usize);
        map_args!(ctx.args, 1, buf, usize);
        super::do_statfs(path, buf) as usize
    }
}

pub(crate) mod sys_fstatfs {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, fd, i32);
        map_args!(ctx.args, 1, buf, usize);
        super::do_fstatfs(fd, buf) as usize
    }
}

pub(crate) mod sys_umask {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, mask, usize);
        super::do_umask(mask) as usize
    }
}

pub(crate) mod sys_sysinfo {
    use crate::syscall_handlers::Context;

    pub fn handle_context(ctx: &Context) -> usize {
        map_args!(ctx.args, 0, buf, usize);
        super::do_sysinfo(buf) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's own harness, not the std one.
    use blueos_test_macro::test;

    #[test]
    fn the_layout_is_the_linux_abi_one() {
        // Eight 64-bit words, the two 16-bit counters, two more words and the
        // unit, then the padding up to eight-byte alignment: what a riscv64
        // program's `struct sysinfo` is.
        assert_eq!(size_of::<Sysinfo>(), 112);
        assert_eq!(size_of::<Statfs>(), size_of::<libc::statfs>());
    }

    #[test]
    fn a_null_buffer_is_a_fault_in_every_one_of_them() {
        assert_eq!(do_statfs(0, 0), error::code::EFAULT.to_errno() as isize);
        assert_eq!(do_fstatfs(3, 0), error::code::EFAULT.to_errno() as isize);
        assert_eq!(do_sysinfo(0), error::code::EFAULT.to_errno() as isize);
    }

    #[test]
    fn the_mask_clears_permission_bits_and_leaves_the_rest() {
        // `umask 022`: group and others lose write, the owner keeps everything.
        assert_eq!(mask_mode(0o666, 0o022), 0o644);
        // The mask only reaches permission bits: a bit the caller asked for
        // above them — set-uid here — is not its to clear.
        assert_eq!(mask_mode(0o4755, 0o022), 0o4755);
        assert_eq!(mask_mode(0o777, 0o077), 0o700);
        assert_eq!(mask_mode(0o777, 0), 0o777);
    }
}
