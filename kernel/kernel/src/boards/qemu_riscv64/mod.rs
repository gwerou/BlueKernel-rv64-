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

mod board;
mod config;
use crate::{
    arch,
    arch::riscv::{local_irq_enabled, trap_entry, Context},
    boards::{
        board_desc::{BoardDesc, IntcDesc},
        fdt_source,
    },
    drivers::{ic::plic::Plic, msip::Msip},
    scheduler,
    support::SmpStagedInit,
    time,
};
use blueos_driver::uart::ns16x50::Ns16x50Isr;
use blueos_hal::{clock::Clock, isr::IsrDesc};
pub use board::BOARD;
pub use config::{MEMORY_BANKS, PHYS_DRAM_BASE, PHYS_DRAM_SIZE};
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use spin::Once;

/// The PLIC handle. Its base comes from the device tree when the firmware
/// handed one over; the compile-time `config::PLIC_BASE` is the fallback for
/// the boot path that runs without a DTB.
static PLIC: Once<Plic> = Once::new();

fn plic() -> &'static Plic {
    PLIC.get().expect("the PLIC is initialized by board::init")
}

/// Build the PLIC from the parsed description, or fall back to the board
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
/// Both start at the board literal so the pre-`board::init` path is unchanged,
/// and `board::init` overwrites them from the parsed description when the
/// firmware supplied one. The console device and its interrupt handler read
/// them on every access instead of caching a value, so a single write here
/// moves the whole console.
static UART0_BASE: AtomicUsize = AtomicUsize::new(config::NS16550_UART0_BASE as usize);
static UART0_IRQ: AtomicU32 = AtomicU32::new(config::NS16550_UART0_IRQNUM.number() as u32);

fn uart0_base() -> usize {
    UART0_BASE.load(Ordering::Relaxed)
}

/// The console's PLIC interrupt line, as the PLIC API takes it.
fn uart0_irq() -> u32 {
    UART0_IRQ.load(Ordering::Relaxed)
}

/// Adopt the console the tree names, keeping the board literal for whatever the
/// tree leaves out.
fn adopt_uart_from(fdt: Option<&BoardDesc>) {
    let Some(uart) = fdt.and_then(|desc| desc.uart) else {
        return;
    };
    UART0_BASE.store(uart.base, Ordering::Relaxed);
    UART0_IRQ.store(uart.irq, Ordering::Relaxed);
}

pub use crate::devices::clock::riscv_clock::QemuRiscvClock as ClockImpl;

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
    let cpu_id = arch::current_cpu_id();
    let irq = plic().claim(cpu_id);
    if irq == uart0_irq() {
        UART0_ISR.service_isr();
    }
    plic().complete(cpu_id, irq);
}

static STAGING: SmpStagedInit = SmpStagedInit::new();

pub(crate) fn init() {
    assert!(!local_irq_enabled());
    STAGING.run(0, true, crate::boot::init_runtime);
    STAGING.run(1, true, crate::boot::init_heap);
    STAGING.run(2, false, init_vector_table);
    STAGING.run(3, false, ClockImpl::stop);
    // From now on, all work will be done by core 0.
    if arch::current_cpu_id() != 0 {
        scheduler::wait_and_then_start_schedule();
        unreachable!("Secondary cores should have jumped to the scheduler");
    }
    // The console the firmware described, if it described one.
    adopt_uart_from(fdt_source::get());
    // Enable UART0 in PLIC.
    PLIC.call_once(init_plic);
    plic().enable(arch::current_cpu_id(), uart0_irq());
    // Set UART0 priority in PLIC.
    plic().set_priority(uart0_irq(), 1);
}

crate::define_peripheral! {
    (console_uart, blueos_driver::uart::ns16x50::Ns16x50,
     blueos_driver::uart::ns16x50::Ns16x50::dynamic(uart0_base)),
}

crate::define_pin_states!(None);

type MyMsip = Msip<0x0200_0000>;

#[inline(always)]
pub(crate) fn send_ipi(hart: usize) {
    MyMsip::send_ipi(hart)
}

#[inline(always)]
pub(crate) fn clear_ipi(hart: usize) {
    MyMsip::clear_ipi(hart)
}

static UART0_ISR: Ns16x50Isr<crate::drivers::serial::Serial> = Ns16x50Isr::dynamic(
    uart0_base,
    &crate::drivers::serial::TTY_SERIAL,
    Some(crate::drivers::serial::Serial::xmitchars),
    Some(crate::drivers::serial::Serial::recvchars),
);
