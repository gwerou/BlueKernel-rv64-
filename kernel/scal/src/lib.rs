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

#![no_std]

#[cfg(not(syscall_mode = "dsc"))]
pub mod platform;

/// Translating native numbers for a kernel whose table is keyed by Linux
/// numbers, without touching a number the caller already wrote in Linux form.
///
/// A `blueos_header::syscalls::NR` token goes through the translation table
/// (`blueos_header::syscalls::linux`); an integer is passed through as it is,
/// because payloads written against the Linux ABI name their calls by number
/// directly. A native call with no Linux equivalent translates to `UNMAPPED`,
/// which the kernel answers with `ENOSYS`.
#[cfg(syscall_mode = "linux_abi")]
mod linux_abi {
    /// Any value `bk_syscall!` accepts as a syscall number.
    pub trait SyscallNumber {
        fn syscall_number(self) -> usize;
    }

    impl SyscallNumber for blueos_header::syscalls::NR {
        #[inline(always)]
        fn syscall_number(self) -> usize {
            blueos_header::syscalls::linux::number(self as usize)
        }
    }

    macro_rules! passthrough {
        ($($ty:ty),* $(,)?) => {
            $(impl SyscallNumber for $ty {
                #[inline(always)]
                fn syscall_number(self) -> usize {
                    self as usize
                }
            })*
        };
    }
    passthrough!(usize, isize, u8, u16, u32, u64, i32, i64);

    #[inline(always)]
    pub fn number<T: SyscallNumber>(native: T) -> usize {
        native.syscall_number()
    }
}

#[cfg(syscall_mode = "linux_abi")]
pub use linux_abi::number as linux_number;

/// The generated Linux syscall numbers, for callers that issue a Linux-only
/// call directly (`bk_syscall!(LinuxSysno::Openat as usize, ...)`) — an
/// integer argument to `bk_syscall!` is passed through untranslated.
#[cfg(syscall_mode = "linux_abi")]
pub use linux_syscalls::LinuxSysno;

/// The number a `bk_syscall!` argument stands for: the native number itself in
/// `swi`/`dsc`, the Linux equivalent in `linux_abi`.
#[cfg(syscall_mode = "linux_abi")]
#[macro_export]
macro_rules! syscall_nr {
    ($nr:expr_2021) => {
        $crate::linux_number($nr)
    };
}

#[cfg(not(syscall_mode = "linux_abi"))]
#[macro_export]
macro_rules! syscall_nr {
    ($nr:expr_2021) => {
        $nr as usize
    };
}

#[cfg(not(syscall_mode = "dsc"))]
#[macro_export]
macro_rules! bk_syscall {
    ($nr:expr_2021) => {
        unsafe { $crate::platform::syscall0($crate::syscall_nr!($nr)) }
    };
    ($nr:expr_2021, $a1:expr_2021) => {
        unsafe { $crate::platform::syscall1($crate::syscall_nr!($nr), $a1 as usize) }
    };
    ($nr:expr_2021, $a1:expr_2021, $a2:expr_2021) => {
        unsafe { $crate::platform::syscall2($crate::syscall_nr!($nr), $a1 as usize, $a2 as usize) }
    };
    ($nr:expr_2021, $a1:expr_2021, $a2:expr_2021, $a3:expr_2021) => {
        unsafe {
            $crate::platform::syscall3(
                $crate::syscall_nr!($nr),
                $a1 as usize,
                $a2 as usize,
                $a3 as usize,
            )
        }
    };
    ($nr:expr_2021, $a1:expr_2021, $a2:expr_2021, $a3:expr_2021, $a4:expr_2021) => {
        unsafe {
            $crate::platform::syscall4(
                $crate::syscall_nr!($nr),
                $a1 as usize,
                $a2 as usize,
                $a3 as usize,
                $a4 as usize,
            )
        }
    };
    ($nr:expr_2021, $a1:expr_2021, $a2:expr_2021, $a3:expr_2021, $a4:expr_2021, $a5:expr_2021) => {
        unsafe {
            $crate::platform::syscall5(
                $crate::syscall_nr!($nr),
                $a1 as usize,
                $a2 as usize,
                $a3 as usize,
                $a4 as usize,
                $a5 as usize,
            )
        }
    };
    ($nr:expr_2021, $a1:expr_2021, $a2:expr_2021, $a3:expr_2021, $a4:expr_2021, $a5:expr_2021, $a6:expr_2021) => {
        unsafe {
            $crate::platform::syscall6(
                $crate::syscall_nr!($nr),
                $a1 as usize,
                $a2 as usize,
                $a3 as usize,
                $a4 as usize,
                $a5 as usize,
                $a6 as usize,
            )
        }
    };
}

#[cfg(syscall_mode = "dsc")]
pub use blueos::bk_syscall;
