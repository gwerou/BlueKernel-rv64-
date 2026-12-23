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
    devices::console::get_console,
    sync::{SpinLock, SpinLockGuard},
};
use blueos_infra::no_let_underscore::IgnoreResult;
use core::{
    fmt, str,
    sync::atomic::{AtomicUsize, Ordering},
};

/// Serialises whole-record console writes across SMP cores. Without this, two
/// `kprintln!` from different hart's trap paths interleave mid-line and the
/// resulting mangled stream breaks host-side log regexes — see PR #16 where
/// fork's two child/parent "user thread exiting" lines collapsed into one,
/// the status codes got rearranged, and the QEMU checker never fired
/// SUCCEED-ON-COUNTS.
///
/// The lock must cover **one whole `format_args!` record**, not one
/// `write_str` chunk: `write_fmt` calls `write_str` once per literal piece and
/// once per argument, so a per-chunk lock still lets another hart slip in
/// between two pieces of the same line. That is why the guard lives here, in
/// the single entry point the `kprintln!` macro uses, and not in
/// `Console::write_str`.
///
/// `EarlyConsole` (boot-before-console) stays unsynchronised; it runs before
/// other cores exist.
static CONSOLE_WRITE_LOCK: SpinLock<()> = SpinLock::new(());

/// No core owns the console.
const NO_CORE: usize = usize::MAX;

/// The core that owns the console right now, or [`NO_CORE`].
///
/// A record prints by handing its pieces to the console device, and on this
/// board that device is the tty — whose `write` takes the same lock a user
/// `write(2)` does. Without this the device write of the owner would reach for
/// the lock it already holds, and a non-reentrant spinlock would stop the core
/// that is supposed to print. Only the owner ever writes this, and there is one
/// owner, so the value never disagrees with the lock.
static CONSOLE_OWNER: AtomicUsize = AtomicUsize::new(NO_CORE);

/// How many times a *kernel record* looks for the lock before printing anyway.
///
/// A writer that gave up on the first look spliced into the line already on the
/// wire, and two threads retiring at the same instant are enough to produce
/// that. It must still never wait without a bound: the owner may be a core that
/// will never finish its line, and a console that has stopped speaking is worse
/// than one duplicated line.
///
/// The bound has to outlast the longest thing a holder does while owning the
/// console. That is not the device write — it is the `format_args!` pass that
/// builds the line, which under emulation costs hundreds of microseconds. At
/// eight thousand spins this budget expired inside a formatting pass often
/// enough to tear a status line and time a boot check out (run 51329536683),
/// so it is set to about a millisecond of guest time: long enough to outlast a
/// record, short enough to still give up on a console that has stopped.
const CONSOLE_WAIT_SPINS: usize = 1 << 20;

/// The console, for as long as this guard lives.
///
/// Nothing else writes to the console in that time, so an unbroken run of bytes
/// reaches the wire in order — which is what makes a line a line. Taking it when
/// this core already owns the console is a no-op, and that is what lets a record
/// print from inside a device write, or a device write log a warning, without
/// the two deadlocking on each other.
#[must_use]
pub struct OutputGuard {
    lock: Option<SpinLockGuard<'static, ()>>,
    /// Whether *this* guard took the lock, as opposed to finding the console
    /// already held by a writer further up this same core's stack.
    owned: bool,
    previous_owner: usize,
}

impl OutputGuard {
    fn none() -> Self {
        Self {
            lock: None,
            owned: false,
            previous_owner: NO_CORE,
        }
    }

    fn take_blocking() -> Self {
        let lock = loop {
            if let Some(lock) = CONSOLE_WRITE_LOCK.try_irqsave_lock() {
                break lock;
            }
            core::hint::spin_loop();
        };
        // Written after the lock is held, exactly as `take` does: the owner is
        // only ever read by a core asking whether it may re-enter.
        let previous_owner = CONSOLE_OWNER.swap(crate::arch::current_cpu_id(), Ordering::AcqRel);
        Self {
            lock: Some(lock),
            owned: true,
            previous_owner,
        }
    }

    fn take() -> Self {
        let lock = wait_for_console();
        let owned = lock.is_some();
        let previous_owner = if owned {
            CONSOLE_OWNER.swap(crate::arch::current_cpu_id(), Ordering::AcqRel)
        } else {
            NO_CORE
        };
        Self {
            lock,
            owned,
            previous_owner,
        }
    }
}

impl Drop for OutputGuard {
    fn drop(&mut self) {
        if self.owned {
            CONSOLE_OWNER.store(self.previous_owner, Ordering::Release);
        }
    }
}

/// Look for the console lock until it is free, the owner finishes, or the budget
/// runs out. `None` means this caller prints without the lock: a mangled line
/// beats a core that cannot report why it stopped.
fn wait_for_console() -> Option<SpinLockGuard<'static, ()>> {
    for _ in 0..CONSOLE_WAIT_SPINS {
        if let Some(guard) = CONSOLE_WRITE_LOCK.try_irqsave_lock() {
            return Some(guard);
        }
        core::hint::spin_loop();
    }
    None
}

/// Whether this core already owns the console.
fn console_owned_here() -> bool {
    CONSOLE_OWNER.load(Ordering::Acquire) == crate::arch::current_cpu_id()
}

/// Take the console for one whole user `write(2)`.
///
/// A `write(2)` is one record as far as the wire is concerned: the caller handed
/// over bytes and expects them to arrive as they were written, and the pieces of
/// two lines are not interchangeable. The caller keeps the guard for the whole
/// write.
pub fn hold_output() -> OutputGuard {
    if console_owned_here() {
        // A record is printing through this very call, or a device write is
        // logging at us; the console is already ours, and taking it again would
        // stop the only core that can release it.
        return OutputGuard::none();
    }
    OutputGuard::take()
}

/// Take the console for one whole user `write(2)`, waiting for as long as that
/// takes.
///
/// A record cannot wait without a bound — a core that has stopped inside a line
/// must not be able to silence the rest of the machine. A `write(2)` can: it is
/// a syscall, the console is held only between taking it and finishing one line,
/// and the holder never waits for the waiter, so the wait ends. Giving the user
/// path a budget instead is what spliced `uefi ok 12B` into the middle of
/// `[INFO] thread [...] user retired` in run 51329536683: the record owned the
/// console while formatting, and the write gave up and printed through it.
pub fn hold_output_blocking() -> OutputGuard {
    if console_owned_here() {
        return OutputGuard::none();
    }
    OutputGuard::take_blocking()
}

/// Print one whole formatted record while owning the console.
///
/// The wait is bounded rather than a blocking acquire: a core that panics while
/// another core is mid-record must still be able to print, because that record
/// may never finish.
pub fn write_record(args: core::fmt::Arguments<'_>) {
    let _guard = hold_output();
    emit(args);
}

fn emit(args: core::fmt::Arguments<'_>) {
    use core::fmt::Write;
    Console {}.write_fmt(args).ok();
}

#[macro_export]
macro_rules! kprintln {
    ($fmt:expr_2021) => ({
        $crate::console::write_record(format_args!(concat!($fmt, "\n")));
    });
    ($fmt:expr_2021, $($arg:tt)*) => ({
        $crate::console::write_record(format_args!(concat!($fmt, "\n"), $($arg)*));
    });
}

/// Provides a way to print messages before the console device is initialized.
/// It directly writes to the UART registers, so it can be used in the early
/// stage of the kernel initialization.
#[macro_export]
macro_rules! kearly_println {
    ($fmt:expr_2021) => ({
        use core::fmt::Write;
        let mut writer = $crate::console::EarlyConsole {};
        writer.write_fmt(format_args!(concat!($fmt, "\n"))).unwrap();
    });
    ($fmt:expr_2021, $($arg:tt)*) => ({
        use core::fmt::Write;
        let mut writer = $crate::console::EarlyConsole {};
        writer.write_fmt(format_args!(concat!($fmt, "\n"), $($arg)*)).unwrap();
    });
}

pub struct Console;
impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        // Deliberately unlocked: `write_record` takes the console once for the
        // whole record, and the device write it makes is recognised as the
        // owner's own. Locking here as well would stop the one core that can
        // release the lock, and locking here *instead* would serialise only
        // individual `write_str` chunks — two harts could still interleave
        // between two chunks of one line.
        get_console().write(0, s.as_bytes(), true).ignore_result();
        Ok(())
    }
}

pub struct EarlyConsole;
impl fmt::Write for EarlyConsole {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        use blueos_hal::{Has8bitDataReg, HasFifo, HasLineStatusReg};
        let uart = crate::boards::get_device!(console_uart);
        for byte in s.as_bytes() {
            #[cfg(usb_serial)]
            if uart.is_bus_busy() {
                continue;
            }

            while uart.is_bus_busy() {}
            uart.write_data8(*byte);
            uart.flush_tx_fifo();
        }
        Ok(())
    }
}
