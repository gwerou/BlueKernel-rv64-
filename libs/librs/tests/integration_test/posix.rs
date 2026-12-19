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

use blueos_test_macro::test;
use core::{ffi::CStr, ptr};
use libc::{c_char, O_CREAT, O_RDWR};
use librs::{
    mqueue::{mq_attr, mq_close, mq_open, mq_receive, mq_send, mq_unlink},
    time::{clock_getres, CLOCK_MONOTONIC},
};

#[test]
fn test_uname() {
    let mut name = core::mem::MaybeUninit::<libc::utsname>::zeroed();
    assert_eq!(unsafe { librs::misc::uname(name.as_mut_ptr()) }, 0);
    let name = unsafe { name.assume_init() };
    unsafe {
        assert_eq!(CStr::from_ptr(name.sysname.as_ptr()).to_bytes(), b"BlueOS");
        assert_eq!(CStr::from_ptr(name.nodename.as_ptr()).to_bytes(), b"blueos");
        let expected_machine: &[u8] = if cfg!(target_arch = "riscv64") {
            b"riscv64"
        } else if cfg!(target_arch = "riscv32") {
            b"riscv32"
        } else if cfg!(target_arch = "aarch64") {
            b"aarch64"
        } else if cfg!(target_arch = "arm") {
            b"arm"
        } else {
            b"unknown"
        };
        assert_eq!(
            CStr::from_ptr(name.machine.as_ptr()).to_bytes(),
            expected_machine
        );
    }
}

#[test]
fn test_clock_getres() {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(unsafe { clock_getres(CLOCK_MONOTONIC, &mut ts) }, 0);
    assert_eq!(ts.tv_sec, 0);
    assert_eq!(ts.tv_nsec, 1);
    assert_eq!(unsafe { clock_getres(12345, &mut ts) }, -1);
}

#[test]
fn test_mqueue_roundtrip() {
    let name = b"/librs_integration_mq\0";
    let attr = mq_attr {
        mq_flags: 0,
        mq_maxmsg: 4,
        mq_msgsize: 32,
        mq_curmsgs: 0,
        pad: [0; 4],
    };
    let mq = unsafe {
        mq_open(
            name.as_ptr() as *const c_char,
            O_CREAT | O_RDWR,
            0o600,
            &attr,
        )
    };
    assert!(mq >= 0);
    let sent = b"hello";
    assert_eq!(
        unsafe { mq_send(mq, sent.as_ptr() as *const c_char, sent.len(), 1) },
        0
    );
    let mut buf = [0u8; 5];
    let mut prio = 0u32;
    let got = unsafe { mq_receive(mq, buf.as_mut_ptr() as *mut c_char, buf.len(), &mut prio) };
    assert_eq!(got, 5);
    assert_eq!(&buf, sent);
    assert_eq!(mq_close(mq), 0);
    assert_eq!(unsafe { mq_unlink(name.as_ptr() as *const c_char) }, 0);
}
