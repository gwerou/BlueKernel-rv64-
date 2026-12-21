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
//
// This code is based on relibc (original license follows):
// https://github.com/redox-os/relibc/blob/master/LICENSE
// standard MIT license

use crate::{
    errno::{Errno, SysCallFailed, ERRNO},
    syscall::{Sys, Syscall},
};
use blueos_header::syscalls::NR::Mprotect;
use blueos_scal::bk_syscall;
use libc::{c_int, c_void, off_t, size_t};

pub const PROT_READ: c_int = 0x0001;
pub const PROT_WRITE: c_int = 0x0002;
pub const PROT_EXEC: c_int = 0x0004;
pub const PROT_NONE: c_int = 0x0000;

pub const MAP_SHARED: c_int = 0x0001;
pub const MAP_PRIVATE: c_int = 0x0002;
pub const MAP_ANONYMOUS: c_int = 0x0020;

pub const MAP_FAILED: *mut c_void = usize::wrapping_neg(1) as *mut c_void;

/// See <https://pubs.opengroup.org/onlinepubs/9799919799/functions/mmap.html>.
/// Anonymous mappings reserve address space; passing a descriptor maps that
/// device's physical pages (the framebuffer path), so both the allocator and a
/// drawing program reach the same entry.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mmap(
    addr: *mut c_void,
    len: size_t,
    prot: c_int,
    flags: c_int,
    fildes: c_int,
    off: off_t,
) -> *mut c_void {
    match unsafe { Sys::mmap(addr, len, prot, flags, fildes, off) } {
        Ok(ptr) => ptr,
        Err(Errno(errno)) => {
            ERRNO.set(errno);
            MAP_FAILED
        }
    }
}

/// See <https://pubs.opengroup.org/onlinepubs/9799919799/functions/munmap.html>.
///
/// Releases the range and its anonymous backing frames back to the kernel,
/// like Linux; a framebuffer mapping only loses its page-table entries. The
/// address and length must be page-aligned, and unmapping a range that holds
/// no mapping succeeds.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn munmap(addr: *mut c_void, len: size_t) -> c_int {
    unsafe { Sys::munmap(addr, len).map(|()| 0).syscall_failed() }
}

/// See <https://pubs.opengroup.org/onlinepubs/9799919799/functions/mprotect.html>.
///
/// Rewrites the permissions of an existing anonymous mapping in place; the
/// backing frames keep their contents. `PROT_WRITE`/`PROT_EXEC` imply
/// `PROT_READ` (Sv39 has no write-only or execute-only leaf). The kernel
/// refuses unaligned ranges (`EINVAL`), ranges with a hole (`ENOMEM`),
/// device or stack mappings (`EPERM`), and `PROT_NONE` (`EINVAL`: Sv39
/// cannot keep a page present yet inaccessible).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mprotect(addr: *mut c_void, len: size_t, prot: c_int) -> c_int {
    let ret = bk_syscall!(Mprotect, addr as usize, len, prot) as isize as c_int;
    if ret < 0 {
        ERRNO.set(-ret);
        -1
    } else {
        ret
    }
}
