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

//! Terminal line settings, and the two ioctls behind a raw-mode console.
//!
//! The kernel's tty already speaks `TCGETS`/`TCSETS` and holds a full termios
//! struct; this is the Rust-side view of it, so an in-tree app can ask for
//! single-byte, unechoed input without going through the C ABI. The struct is
//! the kernel's layout (`devices/tty/termios.rs`), not newlib's, because
//! nothing is translated here — the ioctl carries it verbatim.
//!
//! ```ignore
//! let saved = tty::get(0)?;
//! let mut raw = saved;
//! raw.lflag &= !(tty::ICANON | tty::ECHO);
//! tty::set(0, &raw)?;
//! // ... read one byte at a time, echo and editing are yours now ...
//! tty::set(0, &saved)?;
//! ```

use blueos_header::syscalls::NR::Ioctl;
use blueos_scal::bk_syscall;
use core::ffi::c_void;
use libc::{c_int, c_ulong};

/// The kernel's `struct termios`: four flag words, twelve control characters,
/// two speed words — 36 bytes, no padding.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Termios {
    /// Input flags.
    pub iflag: u32,
    /// Output flags.
    pub oflag: u32,
    /// Control flags.
    pub cflag: u32,
    /// Local flags: `ICANON` and `ECHO` live here.
    pub lflag: u32,
    /// Control characters.
    pub cc: [u8; 12],
    /// Input baud rate.
    pub ispeed: u32,
    /// Output baud rate.
    pub ospeed: u32,
}

/// Canonical input: the reader gets whole lines, and the line discipline does
/// the editing. Clear it to receive bytes as they are typed.
pub const ICANON: u32 = 0x02;
/// Echo input back to the terminal. Clear it when the reader echoes itself.
pub const ECHO: u32 = 0x08;

/// `ioctl` number: read the terminal settings.
const TCGETS: c_ulong = 0x5401;
/// `ioctl` number: apply the terminal settings.
const TCSETS: c_ulong = 0x5402;

/// Read the settings of the terminal behind `fd`.
///
/// Returns the positive errno on failure, the ioctl's own convention.
pub fn get(fd: c_int) -> Result<Termios, i32> {
    let mut settings = Termios {
        iflag: 0,
        oflag: 0,
        cflag: 0,
        lflag: 0,
        cc: [0; 12],
        ispeed: 0,
        ospeed: 0,
    };
    let arg = &mut settings as *mut Termios as *mut c_void;
    let ret = bk_syscall!(Ioctl, fd, TCGETS, arg) as isize;
    if ret != 0 {
        return Err((-ret) as i32);
    }
    Ok(settings)
}

/// Apply `settings` to the terminal behind `fd`.
///
/// Returns the positive errno on failure, the ioctl's own convention.
pub fn set(fd: c_int, settings: &Termios) -> Result<(), i32> {
    let arg = settings as *const Termios as *mut c_void;
    let ret = bk_syscall!(Ioctl, fd, TCSETS, arg) as isize;
    if ret != 0 {
        return Err((-ret) as i32);
    }
    Ok(())
}

/// Whether the terminal currently edits lines and echoes them.
pub fn is_cooked(settings: &Termios) -> bool {
    settings.lflag & (ICANON | ECHO) == (ICANON | ECHO)
}
