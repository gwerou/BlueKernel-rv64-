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

/// No core is inside a record.
const NO_CORE: usize = usize::MAX;

/// The core that is inside a record right now, or [`NO_CORE`].
///
/// A record prints by handing its pieces to the console device, and on this
/// board that device is the tty — whose `write` takes the same lock a user
/// `write(2)` does. Without this marker the record's own device write would
/// reach for the lock it already holds.
static RECORD_OWNER: AtomicUsize = AtomicUsize::new(NO_CORE);

/// How long a record waits for the writer that holds the lock, or rather how
/// many times it looks: a record that gave up on the first look splices into
/// the line already on the wire, and two threads retiring at the same instant
/// are enough to produce that. It must still never wait forever — the holder
/// may be a panic that will not finish its line.
const RECORD_WAIT_SPINS: usize = 20_000;

/// Print one whole formatted record while holding the console write lock.
///
/// Acquired with `try_irqsave_lock` rather than a blocking acquire: a core
/// that panics while another core is mid-record must still be able to print,
/// because that record may never finish. Interleaved output in that narrow
/// window is strictly better than a lockup on the panic path.
pub fn write_record(args: core::fmt::Arguments<'_>) {
    let guard = wait_for_console();
    let this_core = crate::arch::current_cpu_id();
    // Restore the previous owner rather than clear it: a record printed from
    // inside a record — the device write logging a warning, say — must leave
    // the outer owner in place when the inner one finishes.
    let previous = RECORD_OWNER.swap(this_core, Ordering::AcqRel);
    emit(args);
    RECORD_OWNER.store(previous, Ordering::Release);
    drop(guard);
}

/// Look for the console lock until it is free, the writer finishes, or the
/// budget runs out. Returns `None` when the caller prints anyway — an
/// interleaved line is strictly better than a console that never speaks.
fn wait_for_console() -> Option<SpinLockGuard<'static, ()>> {
    for _ in 0..RECORD_WAIT_SPINS {
        if let Some(guard) = CONSOLE_WRITE_LOCK.try_irqsave_lock() {
            return Some(guard);
        }
        core::hint::spin_loop();
    }
    None
}

/// Whether the lock, if it is held, is held by a record on this core — i.e. the
/// caller *is* that record's device write and must not take it again.
pub fn recording_on_this_core() -> bool {
    RECORD_OWNER.load(Ordering::Acquire) == crate::arch::current_cpu_id()
}

/// Hold the console for one whole user `write(2)`.
///
/// Waits rather than tries: the caller is a thread that expects its bytes to
/// arrive as one run, and the record it may be waiting for is short. The lock
/// is taken before the tty's own termios lock so both writers acquire the two
/// in the same order.
pub fn lock_output() -> SpinLockGuard<'static, ()> {
    CONSOLE_WRITE_LOCK.irqsave_lock()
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
        // Deliberately unlocked: the whole-record lock is taken once by
        // `write_record` (i.e. by `kprintln!`). Locking here as well would
        // self-deadlock on the non-reentrant spinlock, and locking here
        // instead would only serialise individual `write_str` chunks — two
        // harts could still interleave between two chunks of one line.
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
