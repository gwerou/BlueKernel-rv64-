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

use crate::{
    errno::{Errno, SysCallFailed, ERRNO},
    syscall::{Sys, Syscall},
};
use core::ptr;
use libc::{c_char, c_int, c_long, c_uint, mode_t, size_t, ssize_t, timespec};

#[repr(C)]
pub struct mq_attr {
    pub mq_flags: c_long,
    pub mq_maxmsg: c_long,
    pub mq_msgsize: c_long,
    pub mq_curmsgs: c_long,
    pub pad: [c_long; 4],
}

#[unsafe(no_mangle)]
pub extern "C" fn mq_close(mq: c_int) -> c_int {
    // mqueue descriptors live in the kernel's mqueue registry, not the VFS fd
    // table, so this must use MqClose rather than close(2).
    Sys::mq_close(mq).map(|()| 0).syscall_failed()
}

fn canonical_name(name: *const c_char) -> Result<*const c_char, Errno> {
    if name.is_null() {
        return Err(Errno(libc::EINVAL));
    }
    // SAFETY: non-null and checked like the C string entry points below.
    let first = unsafe { *name };
    if first == b'/' as c_char {
        Ok(unsafe { name.add(1) })
    } else {
        Ok(name)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mq_open(
    name: *const c_char,
    oflag: c_int,
    mode: mode_t,
    attr: *const mq_attr,
) -> c_int {
    let canonical = match canonical_name(name) {
        Ok(name) => name,
        Err(Errno(errno)) => {
            ERRNO.set(errno);
            return -1;
        }
    };

    unsafe { Sys::mq_open(canonical, oflag, mode, attr) }
        .map(|fd| fd as c_int)
        .syscall_failed()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mq_unlink(name: *const c_char) -> c_int {
    let canonical = match canonical_name(name) {
        Ok(name) => name,
        Err(Errno(errno)) => {
            ERRNO.set(errno);
            return -1;
        }
    };
    unsafe { Sys::mq_unlink(canonical) }
        .map(|_| 0)
        .syscall_failed()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mq_getattr(mqdes: c_int, attr: *mut mq_attr) -> c_int {
    if attr.is_null() {
        ERRNO.set(libc::EINVAL);
        return -1;
    }
    unsafe { Sys::mq_getsetattr(mqdes, ptr::null_mut(), attr) }
        .map(|_| 0)
        .syscall_failed()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mq_setattr(mqdes: c_int, new: *const mq_attr, old: *mut mq_attr) -> c_int {
    unsafe { Sys::mq_getsetattr(mqdes, new as *mut mq_attr, old) }
        .map(|_| 0)
        .syscall_failed()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mq_send(
    mqdes: c_int,
    msg_ptr: *const c_char,
    msg_len: size_t,
    msg_prio: c_uint,
) -> c_int {
    unsafe { Sys::mq_timedsend(mqdes, msg_ptr, msg_len, msg_prio, ptr::null()) }
        .map(|_| 0)
        .syscall_failed()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mq_timedsend(
    mqdes: c_int,
    msg_ptr: *const c_char,
    msg_len: size_t,
    msg_prio: c_uint,
    timeout: *const timespec,
) -> c_int {
    unsafe { Sys::mq_timedsend(mqdes, msg_ptr, msg_len, msg_prio, timeout) }
        .map(|_| 0)
        .syscall_failed()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mq_receive(
    mqdes: c_int,
    msg_ptr: *mut c_char,
    msg_len: size_t,
    msg_prio: *mut c_uint,
) -> ssize_t {
    unsafe { Sys::mq_timedreceive(mqdes, msg_ptr, msg_len, msg_prio, ptr::null()) }
        .map(|n| n as ssize_t)
        .syscall_failed()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mq_timedreceive(
    mqdes: c_int,
    msg_ptr: *mut c_char,
    msg_len: size_t,
    msg_prio: *mut c_uint,
    timeout: *const timespec,
) -> ssize_t {
    unsafe { Sys::mq_timedreceive(mqdes, msg_ptr, msg_len, msg_prio, timeout) }
        .map(|n| n as ssize_t)
        .syscall_failed()
}
