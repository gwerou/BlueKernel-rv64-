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

use crate::{arch, support::DisableInterruptGuard, time, types::Uint};
use blueos_kconfig::CONFIG_NUM_CORES as NUM_CORES;
use core::sync::atomic::Ordering;
use spin::RwLock;

// Nesting level might not be very large, use AtomicUint here.
pub(crate) static mut IRQ_NESTING_COUNT: [Uint; NUM_CORES as usize] =
    [const { 0 }; NUM_CORES as usize];

/// A function that services one interrupt line.
///
/// The line number is passed in, so one function can serve several lines
/// without a second registration and without a closure that would need an
/// allocation. Handlers run in interrupt context with the line still masked at
/// the controller, and must not sleep.
pub type IrqHandlerFn = fn(usize);

/// What `request_irq` hands back and `free_irq` needs.
///
/// It carries the line, the name and the slot. The slot alone would not do: a
/// freed slot is reused by the next registration, so a stale handle would then
/// free whichever driver moved in — including a different driver sharing the
/// same line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IrqRegistration {
    irq: usize,
    name: &'static str,
    slot: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqError {
    /// Every slot is taken. The table is fixed-size on purpose: registration
    /// happens while interrupts are off, and an allocator there would be a
    /// lock the handler path cannot afford.
    TableFull,
    /// The same line and name are already registered.
    AlreadyRegistered,
    /// The registration was never made, or has already been freed.
    NotRegistered,
}

/// Enough for the console, the timer, the block and network devices and their
/// peers on the boards this port supports, with room to spare.
const MAX_IRQ_HANDLERS: usize = 32;

#[derive(Clone, Copy)]
struct IrqEntry {
    irq: usize,
    name: &'static str,
    handler: IrqHandlerFn,
}

struct IrqTable {
    entries: [Option<IrqEntry>; MAX_IRQ_HANDLERS],
}

impl IrqTable {
    const fn new() -> Self {
        Self {
            entries: [const { None }; MAX_IRQ_HANDLERS],
        }
    }
}

/// The live registrations.
///
/// Several handlers may share a line, which is what a PCI-era controller will
/// need; `request_irq` only rejects the same line and name twice, so a driver
/// cannot silently install itself over itself on a second probe.
static IRQ_TABLE: RwLock<IrqTable> = RwLock::new(IrqTable::new());

/// Programs the controller so `irq` can reach this hart.
///
/// Claiming a line and arming it are one step for a driver, but what arming
/// means is board knowledge: a PLIC wants a hart id and a per-line priority, a
/// GIC wants a distributor target. The board installs this hook once, before
/// the first `request_irq`, and registration then arms the line it claimed.
pub type IrqLineEnabler = fn(usize);

/// The board's controller hook, absent on a board that arms lines itself.
static LINE_ENABLER: RwLock<Option<IrqLineEnabler>> = RwLock::new(None);

/// Install the controller hook. Registrations made afterwards arm themselves.
///
/// Call this before the first `request_irq`: a line claimed earlier is not
/// armed retroactively, because a board that arms its own lines may already
/// have done so and re-enabling is controller-specific policy.
pub(crate) fn set_line_enabler(enabler: IrqLineEnabler) {
    *LINE_ENABLER.write() = Some(enabler);
}

/// Go back to "the board arms its own lines". Test-only: the boot path installs
/// the hook once and never takes it back.
#[cfg(test)]
pub(crate) fn clear_line_enabler() {
    *LINE_ENABLER.write() = None;
}

/// Claim an interrupt line, install `handler`, and arm the line at the
/// controller when the board provided a hook.
///
/// The handler is in the table before the arm: an enable may let an interrupt
/// through on this hart immediately, and the dispatcher has to find something
/// to run. Nothing here disables interrupts itself, because the boot path
/// already has them off and taking a lock a handler might hold would be worse
/// than useless.
pub(crate) fn request_irq(
    irq: usize,
    name: &'static str,
    handler: IrqHandlerFn,
) -> Result<IrqRegistration, IrqError> {
    let mut table = IRQ_TABLE.write();
    if table
        .entries
        .iter()
        .flatten()
        .any(|entry| entry.irq == irq && entry.name == name)
    {
        return Err(IrqError::AlreadyRegistered);
    }
    let slot = table
        .entries
        .iter()
        .position(Option::is_none)
        .ok_or(IrqError::TableFull)?;
    table.entries[slot] = Some(IrqEntry { irq, name, handler });
    let registration = IrqRegistration { irq, name, slot };
    drop(table);
    // Neither lock is held while the controller is programmed: a PLIC write is
    // slow, and another hart may be claiming a line at the same time.
    if let Some(enabler) = *LINE_ENABLER.read() {
        enabler(irq);
    }
    Ok(registration)
}

/// Drop a registration. The line keeps any other handler it shares.
pub(crate) fn free_irq(registration: IrqRegistration) -> Result<(), IrqError> {
    let mut table = IRQ_TABLE.write();
    match table.entries[registration.slot] {
        Some(entry) if entry.irq == registration.irq && entry.name == registration.name => {
            table.entries[registration.slot] = None;
            Ok(())
        }
        _ => Err(IrqError::NotRegistered),
    }
}

/// Run every handler registered for `irq`, and report whether any ran.
///
/// The handler is copied out and the lock released before the call: a handler
/// has to be free to take a lock of its own, and another hart servicing a
/// different line must not queue behind this one. Per-line tracing happens
/// here so the count in `/proc/interrupts` matches the number of times a
/// handler actually ran rather than the number of times the controller raised
/// the line.
pub(crate) fn dispatch(irq: usize) -> bool {
    let mut served = false;
    for slot in 0..MAX_IRQ_HANDLERS {
        let handler = {
            let table = IRQ_TABLE.read();
            match table.entries[slot] {
                Some(entry) if entry.irq == irq => Some(entry.handler),
                _ => None,
            }
        };
        let Some(handler) = handler else {
            continue;
        };
        let _trace = IrqTrace::new(arch::irq::IrqNumber::new(irq));
        handler(irq);
        served = true;
    }
    served
}

/// The registrations, sorted by line, with how often each one ran.
#[cfg(procfs)]
pub(crate) fn snapshot() -> alloc::vec::Vec<(usize, &'static str, u64)> {
    let table = IRQ_TABLE.read();
    let mut rows: alloc::vec::Vec<(usize, &'static str, u64)> = table
        .entries
        .iter()
        .flatten()
        .map(|entry| (entry.irq, entry.name, count(entry.irq)))
        .collect();
    rows.sort_unstable_by_key(|row| row.0);
    rows
}

#[cfg(procfs)]
fn count(irq: usize) -> u64 {
    irq_trace::IRQ_COUNTERS
        .get(irq)
        .map(|counter| counter.load(Ordering::Relaxed) as u64)
        .unwrap_or(0)
}

pub struct IrqTrace {
    irq_number: arch::irq::IrqNumber,
}

impl IrqTrace {
    pub fn new(irq_number: arch::irq::IrqNumber) -> Self {
        let irq_trace = Self { irq_number };
        irq_trace.enter();
        irq_trace
    }

    #[inline]
    fn enter(&self) {
        enter_irq();
        #[cfg(procfs)]
        // A controller is free to hand out a line beyond the table: the
        // counter is diagnostics, and losing it beats panicking in an
        // interrupt handler.
        if let Some(counter) = irq_trace::IRQ_COUNTERS.get(usize::from(self.irq_number)) {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    fn leave(&self) {
        leave_irq();
    }
}

impl Drop for IrqTrace {
    fn drop(&mut self) {
        self.leave();
    }
}

pub fn is_in_irq() -> bool {
    let _dig = DisableInterruptGuard::new();
    unsafe { IRQ_NESTING_COUNT[arch::current_cpu_id()] != 0 }
}

#[inline]
unsafe fn increment_nesting_count() -> usize {
    let id = arch::current_cpu_id();
    unsafe {
        let old = IRQ_NESTING_COUNT[id];
        IRQ_NESTING_COUNT[id] = old + 1;
        old as usize
    }
}

#[inline]
unsafe fn decrement_nesting_count() -> usize {
    let id = arch::current_cpu_id();
    unsafe {
        let old = IRQ_NESTING_COUNT[id];
        IRQ_NESTING_COUNT[id] = old - 1;
        old as usize
    }
}

// This might be called from assembly code, use extern "C" here.
pub extern "C" fn enter_irq() -> usize {
    let _dig = DisableInterruptGuard::new();
    #[cfg(procfs)]
    unsafe {
        irq_trace::PER_CPU_TRACE_INFO[arch::current_cpu_id()].on_enter();
    }
    unsafe { increment_nesting_count() + 1 }
}

pub extern "C" fn leave_irq() -> usize {
    // The trap-return path calls this after it loaded the frame pointer it
    // means to restore, so `sp` here is the stack the resumed context will run
    // on. A value outside the kernel window means the resumed pointer was a
    // user address, and the `call` that got us here already pushed the return
    // address into user memory — in M-mode, where nothing translates it. Print
    // only that case: a healthy trap would otherwise log on every interrupt.
    #[cfg(target_arch = "riscv64")]
    {
        let sp: usize;
        unsafe { core::arch::asm!("mv {}, sp", out(reg) sp, options(nostack, nomem)) };
        if sp < 0x4000_0000 {
            crate::kearly_println!(
                "[C#{}] leave_irq on a non-kernel sp=0x{:x}",
                crate::arch::current_cpu_id(),
                sp
            );
        }
    }
    let _dig = DisableInterruptGuard::new();
    #[cfg(procfs)]
    unsafe {
        irq_trace::PER_CPU_TRACE_INFO[arch::current_cpu_id()].on_leave();
    }
    unsafe { decrement_nesting_count() - 1 }
}

#[cfg(procfs)]
pub mod irq_trace {
    use crate::{arch::irq::INTERRUPT_TABLE_LEN, time};
    use blueos_kconfig::CONFIG_NUM_CORES as NUM_CORES;
    use core::sync::atomic::AtomicUsize;

    pub static IRQ_COUNTERS: [AtomicUsize; INTERRUPT_TABLE_LEN] =
        [const { AtomicUsize::new(0) }; INTERRUPT_TABLE_LEN];

    pub static mut PER_CPU_TRACE_INFO: [IrqTraceInfo; NUM_CORES as usize] = {
        [const {
            IrqTraceInfo {
                last_irq_enter_cycles: 0,
                total_irq_process_cycles: 0,
            }
        }; NUM_CORES as usize]
    };

    pub struct IrqTraceInfo {
        pub last_irq_enter_cycles: u64,
        pub total_irq_process_cycles: u64,
    }

    impl IrqTraceInfo {
        #[inline]
        pub fn on_enter(&mut self) {
            self.last_irq_enter_cycles = time::current_clock_cycles();
        }

        #[inline]
        pub fn on_leave(&mut self) {
            let current_cycles = time::current_clock_cycles();
            self.total_irq_process_cycles =
                current_cycles.saturating_sub(self.last_irq_enter_cycles);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;
    use core::sync::atomic::{AtomicUsize, Ordering};

    static SERVED: AtomicUsize = AtomicUsize::new(0);

    fn counting_handler(_irq: usize) {
        SERVED.fetch_add(1, Ordering::Relaxed);
    }

    fn reset() {
        SERVED.store(0, Ordering::Relaxed);
    }

    #[test]
    fn a_handler_runs_only_for_its_own_line() {
        reset();
        let registration = request_irq(120, "test-own-line", counting_handler).unwrap();
        assert!(!dispatch(121));
        assert!(dispatch(120));
        assert_eq!(SERVED.load(Ordering::Relaxed), 1);
        free_irq(registration).unwrap();
        assert!(!dispatch(120));
    }

    #[test]
    fn the_same_line_and_name_cannot_register_twice() {
        let registration = request_irq(121, "test-duplicate", counting_handler).unwrap();
        assert_eq!(
            request_irq(121, "test-duplicate", counting_handler),
            Err(IrqError::AlreadyRegistered)
        );
        // A different name is a second driver sharing the line, which is
        // allowed: that is what a shared PCI line needs.
        let shared = request_irq(121, "test-shared", counting_handler).unwrap();
        reset();
        assert!(dispatch(121));
        assert_eq!(SERVED.load(Ordering::Relaxed), 2);
        free_irq(shared).unwrap();
        reset();
        assert!(dispatch(121));
        assert_eq!(SERVED.load(Ordering::Relaxed), 1);
        free_irq(registration).unwrap();
        assert!(!dispatch(121));
    }

    #[test]
    fn a_freed_registration_cannot_free_its_replacement() {
        let registration = request_irq(122, "test-stale", counting_handler).unwrap();
        free_irq(registration).unwrap();
        assert_eq!(free_irq(registration), Err(IrqError::NotRegistered));

        let replacement = request_irq(122, "test-replacement", counting_handler).unwrap();
        // The old registration may now name the slot the replacement took; it
        // must be rejected rather than take the new handler down.
        assert_eq!(free_irq(registration), Err(IrqError::NotRegistered));
        assert!(dispatch(122));
        free_irq(replacement).unwrap();
    }

    /// Serialises the tests that install a controller hook: the hook is
    /// global, and the other tests run their own registrations against it.
    static HOOK_LOCK: spin::Mutex<()> = spin::Mutex::new(());

    static ARMED: AtomicUsize = AtomicUsize::new(0);

    /// Records only the two lines the tests below claim, so a registration from
    /// a concurrently running test cannot move the counter.
    fn record_arming(irq: usize) {
        if irq == 123 || irq == 124 {
            ARMED.store(irq, Ordering::Relaxed);
        }
    }

    #[test]
    fn claiming_a_line_arms_it() {
        let _guard = HOOK_LOCK.lock();
        ARMED.store(0, Ordering::Relaxed);
        set_line_enabler(record_arming);
        let registration = request_irq(123, "test-armed", counting_handler).unwrap();
        assert_eq!(
            ARMED.load(Ordering::Relaxed),
            123,
            "the board hook runs for the line that was just claimed"
        );
        free_irq(registration).unwrap();
        clear_line_enabler();
    }

    #[test]
    fn a_rejected_registration_arms_nothing() {
        let _guard = HOOK_LOCK.lock();
        ARMED.store(0, Ordering::Relaxed);
        set_line_enabler(record_arming);
        let registration = request_irq(124, "test-twice", counting_handler).unwrap();
        assert_eq!(ARMED.load(Ordering::Relaxed), 124);
        // The second claim fails before the table is touched, so the controller
        // must not be programmed again: the line already belongs to a driver.
        ARMED.store(0, Ordering::Relaxed);
        assert_eq!(
            request_irq(124, "test-twice", counting_handler),
            Err(IrqError::AlreadyRegistered)
        );
        assert_eq!(ARMED.load(Ordering::Relaxed), 0);
        free_irq(registration).unwrap();
        clear_line_enabler();
    }
}
