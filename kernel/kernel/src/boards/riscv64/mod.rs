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

// This code is based on
// https://github.com/eclipse-threadx/threadx/blob/master/ports/risc-v64/gnu/example_build/qemu_virt/hwtimer.c
// https://github.com/eclipse-threadx/threadx/blob/master/ports/risc-v64/gnu/example_build/qemu_virt/trap.c
// https://github.com/eclipse-threadx/threadx/blob/master/ports/risc-v64/gnu/example_build/qemu_virt/uart.c
// Copyright (c) 2024 - present Microsoft Corporation
// SPDX-License-Identifier: MIT
//
// Generic RISC-V 64 support: the fallback literals describe the common `virt`
// layout, while the real machine (DRAM, CLINT/ACLINT, PLIC and console) is
// adopted from the device tree at boot. No board-specific build is required.

mod board;
mod config;
use crate::{
    arch,
    arch::riscv::{local_irq_enabled, trap_entry, Context},
    boards::{
        board_desc::{BoardDesc, IntcDesc, TimerDesc},
        fdt_source,
    },
    drivers::{
        ic::plic::{Plic, PlicPrivilege},
        msip::Msip,
        timer::RiscvTimer,
    },
    irq, scheduler,
    support::SmpStagedInit,
    time,
};
use blueos_driver::uart::ns16x50::{Ns16x50Isr, RegLayout};
use blueos_hal::{clock::Clock, isr::IsrDesc};
pub use board::BOARD;
pub use config::{MEMORY_BANKS, PHYS_DRAM_BASE, PHYS_DRAM_SIZE};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use spin::Once;

/// The PLIC handle. Its base comes from the device tree when the firmware
/// handed one over; the compile-time `config::PLIC_BASE` is the fallback for
/// the boot path that runs without a DTB.
static PLIC: Once<Plic> = Once::new();

fn plic() -> &'static Plic {
    PLIC.get().expect("the PLIC is initialized by board::init")
}

/// Build the PLIC from the parsed description, or fall back to the default
/// literal when the tree names no interrupt controller.
fn init_plic() -> Plic {
    let base = fdt_source::get()
        .and_then(|desc| match desc.intc {
            IntcDesc::Plic { base } => Some(base),
            IntcDesc::None => None,
        })
        .unwrap_or(config::PLIC_BASE);
    Plic::new(base)
}

/// The console's register block and interrupt line.
///
/// Both start at the fallback literal so the pre-`board::init` path is unchanged,
/// and `board::init` overwrites them from the parsed description when the
/// firmware supplied one. The console device and its interrupt handler read
/// them on every access instead of caching a value, so a single write here
/// moves the whole console.
static UART0_BASE: AtomicUsize = AtomicUsize::new(config::NS16550_UART0_BASE as usize);
static UART0_IRQ: AtomicU32 = AtomicU32::new(config::NS16550_UART0_IRQNUM.number() as u32);
/// Whether the console puts four bytes between registers. `virt`'s 16550 does
/// not, and the flag only ever moves if the description names a part that does.
static UART0_WIDE: AtomicBool = AtomicBool::new(false);

fn uart0_base() -> usize {
    UART0_BASE.load(Ordering::Relaxed)
}

fn uart0_layout() -> RegLayout {
    if UART0_WIDE.load(Ordering::Relaxed) {
        RegLayout::Word
    } else {
        RegLayout::Byte
    }
}

/// The console's PLIC interrupt line, as the PLIC API takes it.
fn uart0_irq() -> u32 {
    UART0_IRQ.load(Ordering::Relaxed)
}

/// The CLINT's MTIMER registers and tick rate.
///
/// Same treatment as the console: the fallback literal is used until
/// `board::init` copies whatever the description says over it before anything
/// programs the timer.
static MTIME: AtomicUsize = AtomicUsize::new(board::CLINT_MTIME);
static MTIMECMP: AtomicUsize = AtomicUsize::new(board::CLINT_MTIMECMP);
static TIMEBASE: AtomicU64 = AtomicU64::new(board::TIMEBASE_HZ);

fn mtime() -> usize {
    MTIME.load(Ordering::Relaxed)
}

fn mtimecmp() -> usize {
    MTIMECMP.load(Ordering::Relaxed)
}

fn timebase() -> u64 {
    TIMEBASE.load(Ordering::Relaxed)
}

/// The RISC-V 64 clock: the MTIMER the description named, resolved on every
/// access so one write at boot moves every consumer.
pub struct BoardClock;

impl RiscvTimer for BoardClock {
    fn mtime_ptr() -> usize {
        mtime()
    }

    fn mtimecmp_base_ptr() -> usize {
        mtimecmp()
    }
}

impl Clock for BoardClock {
    fn hz() -> u64 {
        timebase()
    }

    fn estimate_current_cycles() -> u64 {
        <Self as RiscvTimer>::get_mtime()
    }

    fn stop() {
        <Self as RiscvTimer>::stop(arch::current_hart_id())
    }

    fn interrupt_at(deadline: u64) {
        <Self as RiscvTimer>::set_mtimecmp(arch::current_hart_id(), deadline);
    }
}

fn adopt_parsed_description() {
    adopt_from_description(fdt_source::get());
}

/// Adopt what the description names, keeping the fallback literal for whatever
/// it leaves out.
fn adopt_from_description(desc: Option<&BoardDesc>) {
    let Some(desc) = desc else {
        return;
    };
    if let Some(uart) = desc.uart {
        UART0_BASE.store(uart.base, Ordering::Relaxed);
        UART0_IRQ.store(uart.irq, Ordering::Relaxed);
        UART0_WIDE.store(
            super::uart_layout(uart.kind) == RegLayout::Word,
            Ordering::Relaxed,
        );
    }
    if let TimerDesc::Clint {
        mtime,
        mtimecmp,
        msip,
    } = desc.timer
    {
        MTIME.store(mtime, Ordering::Relaxed);
        MTIMECMP.store(mtimecmp, Ordering::Relaxed);
        if let Some(base) = msip {
            MSIP_BASE.store(base, Ordering::Relaxed);
        }
    }
    if desc.timebase_hz != 0 {
        TIMEBASE.store(desc.timebase_hz, Ordering::Relaxed);
    }
}

pub type ClockImpl = BoardClock;

#[inline]
fn init_vector_table() {
    unsafe {
        core::arch::asm!(
            "la {x}, {entry}",
            "csrw mtvec, {x}",
            x = out(reg) _,
            entry = sym trap_entry,
            options(nostack),
        );
    }
}

/// FIXME: The serial port of qemu_riscv32 is not working until
/// we finish the handle_irq function.
pub(crate) fn handle_plic_irq(ctx: &Context, mcause: usize, mtval: usize) {
    let hart_id = arch::current_hart_id();
    let irq = plic().claim_for(hart_id, PlicPrivilege::Machine);
    if irq == 0 {
        // The PLIC reports "nothing pending" as line zero, and every real line
        // starts at one; completing zero would be a no-op at best.
        return;
    }
    if !irq::dispatch(irq as usize) {
        // A line the board enabled without a driver behind it: say so once per
        // interrupt instead of letting it look like a device that went quiet.
        log::warn!("no handler for PLIC line {irq}");
    }
    plic().complete_for(hart_id, PlicPrivilege::Machine, irq);
}

static STAGING: SmpStagedInit = SmpStagedInit::new();

pub(crate) fn init() {
    assert!(!local_irq_enabled());
    STAGING.run(0, true, crate::boot::init_runtime);
    // Stage 0 has cleared `.bss`, so the description parsed at boot is intact.
    // Adopt it before any hart programs the timer in stage 4.
    STAGING.run(1, true, adopt_parsed_description);
    STAGING.run(2, true, crate::boot::init_heap);
    STAGING.run(3, false, init_vector_table);
    // Both `Clock` and `RiscvTimer` have a `stop`; this is the clock's.
    STAGING.run(4, false, <ClockImpl as Clock>::stop);
    // From now on, all work will be done by core 0.
    if arch::current_cpu_id() != 0 {
        scheduler::wait_and_then_start_schedule();
        unreachable!("Secondary cores should have jumped to the scheduler");
    }
    PLIC.call_once(init_plic);
    // A claimed line is armed by the irq layer from here on: the PLIC wants a
    // hart id and a per-line priority, which is board knowledge, so the board
    // hands over a closure instead of every driver reaching for the controller.
    // Programming the controller happens after the handler is registered, so a
    // line never fires into an empty table.
    irq::set_line_enabler(|line| {
        let line = line as u32;
        // Priority before enable: a line acked at priority zero would never be
        // delivered, and the PLIC keeps the priority across a disable.
        plic().set_priority(line, 1);
        plic().enable_for(arch::current_hart_id(), PlicPrivilege::Machine, line);
    });
    irq::request_irq(uart0_irq() as usize, "uart0", |_irq| {
        UART0_ISR.service_isr()
    })
    .expect("the console line is registered once, by core 0");
}

crate::define_peripheral! {
    (console_uart, blueos_driver::uart::ns16x50::Ns16x50,
     blueos_driver::uart::ns16x50::Ns16x50::dynamic(uart0_base, uart0_layout)),
}

/// The block device the shared VFS mounts, when a root filesystem or FAT is on.
///
/// Nothing here registers it: `virtio::init_virtio` claims whatever
/// `virtio,mmio` node the device tree describes and registers the block
/// transport under this name. The runner attaches the image, so `Required` is
/// honest for this configuration: a boot without the disk is a broken
/// configuration, not a shrunken one.
#[cfg(any(fatfs, rootfs_ext4))]
pub const BLOCK_STORAGE_DEVICE_NAME: &str = "virt-storage";
#[cfg(fatfs)]
pub const BLOCK_STORAGE_MOUNT_POINT: &str = "fat";

/// The `embedded_initramfs` image carries its user programs in the built-in
/// initramfs and is meant to boot without any disk attached, so a missing
/// block device is a valid configuration there. Other variants still require
/// the image.
pub const BLOCK_STORAGE_POLICY: crate::boards::BlockStoragePolicy = {
    #[cfg(embedded_initramfs)]
    {
        crate::boards::BlockStoragePolicy::Optional
    }
    #[cfg(not(embedded_initramfs))]
    {
        crate::boards::BlockStoragePolicy::Required
    }
};

crate::define_pin_states!(None);

/// Where the platform's software-interrupt registers are, resolved like the
/// rest of the CLINT: the fallback literal until the description says otherwise.
static MSIP_BASE: AtomicUsize = AtomicUsize::new(board::CLINT_BASE);
static MSIP: Msip = Msip::dynamic(msip_base);

fn msip_base() -> usize {
    MSIP_BASE.load(Ordering::Relaxed)
}

#[inline(always)]
pub(crate) fn send_ipi(hart: usize) {
    MSIP.send_ipi(hart)
}

#[inline(always)]
pub(crate) fn clear_ipi(hart: usize) {
    MSIP.clear_ipi(hart)
}

static UART0_ISR: Ns16x50Isr<crate::drivers::serial::Serial> = Ns16x50Isr::dynamic(
    uart0_base,
    uart0_layout,
    &crate::drivers::serial::TTY_SERIAL,
    Some(crate::drivers::serial::Serial::xmitchars),
    Some(crate::drivers::serial::Serial::recvchars),
);
