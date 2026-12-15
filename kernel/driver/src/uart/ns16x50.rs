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

use blueos_hal::{
    err::{HalError, Result},
    isr::IsrDesc,
    uart::Uart,
    Configuration, Has8bitDataReg, HasFifo, HasInterruptReg, HasLineStatusReg, PlatPeri,
};
use tock_registers::register_bitfields;

/// How far apart a UART's registers sit.
///
/// A 16550-compatible block keeps them one byte apart in 8-bit registers. The
/// DesignWare APB UART that most modern RISC-V SoCs build in keeps the same
/// register file four bytes apart in 32-bit registers. Only the stride and the
/// access width differ, so one driver covers both and the layout becomes a
/// run-time fact, like the base address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegLayout {
    /// One byte per register: `ns16550a` and compatible parts.
    Byte,
    /// Four bytes per register: `snps,dw-apb-uart` and compatible parts.
    Word,
}

impl RegLayout {
    #[inline]
    const fn stride(self) -> usize {
        match self {
            Self::Byte => 1,
            Self::Word => 4,
        }
    }
}

/// A register layout that may only be known once firmware has been read.
pub enum UartLayout {
    Fixed(RegLayout),
    Dynamic(fn() -> RegLayout),
}

impl UartLayout {
    #[inline]
    fn get(&self) -> RegLayout {
        match self {
            Self::Fixed(layout) => *layout,
            Self::Dynamic(layout) => layout(),
        }
    }
}

/// Register numbers, in the order the 16550 defines them.
#[derive(Clone, Copy)]
#[repr(usize)]
enum Reg {
    Rbr = 0,
    Ier = 1,
    Fcr = 2,
    Lcr = 3,
    Mcr = 4,
    Lsr = 5,
    Msr = 6,
}

/// One UART's register file, resolved to an address and a layout.
#[derive(Clone, Copy)]
struct Registers {
    base: usize,
    layout: RegLayout,
}

impl Registers {
    #[inline]
    fn address(&self, reg: Reg) -> *mut u32 {
        (self.base + reg as usize * self.layout.stride()) as *mut u32
    }

    /// Read one register, widened to 32 bits so callers need not care which
    /// layout the part uses.
    #[inline]
    fn read(&self, reg: Reg) -> u32 {
        let address = self.address(reg);
        // SAFETY: `Registers` is only built from a base the caller promised is
        // mapped for the kernel's lifetime, and the access width matches the
        // part.
        match self.layout {
            RegLayout::Byte => unsafe { core::ptr::read_volatile(address as *const u8) as u32 },
            RegLayout::Word => unsafe { core::ptr::read_volatile(address) },
        }
    }

    #[inline]
    fn write(&self, reg: Reg, value: u32) {
        let address = self.address(reg);
        // SAFETY: as in `read`; narrowing to the part's width is what keeps a
        // write from spilling into the neighbouring registers.
        match self.layout {
            RegLayout::Byte => unsafe {
                core::ptr::write_volatile(address as *mut u8, value as u8)
            },
            RegLayout::Word => unsafe { core::ptr::write_volatile(address, value) },
        }
    }

    /// Set or clear `bits`, leaving the rest of the register alone.
    #[inline]
    fn assign_bits(&self, reg: Reg, bits: u32, on: bool) {
        let current = self.read(reg);
        self.write(reg, if on { current | bits } else { current & !bits });
    }
}

macro_rules! define_ns16x50_registers {
    ($base:ident) => {
        register_bitfields! [$base,
            LSR [
                DATA_READY OFFSET(0) NUMBITS(1) [],
                OVERRUN_ERROR OFFSET(1) NUMBITS(1) [],
                PARITY_ERROR OFFSET(2) NUMBITS(1) [],
                FRAMING_ERROR OFFSET(3) NUMBITS(1) [],
                BREAK_INTERRUPT OFFSET(4) NUMBITS(1) [],
                TRANS_HOLD_REG_EMPTY OFFSET(5) NUMBITS(1) [],
                TRANS_EMPTY OFFSET(6) NUMBITS(1) [],
                RECV_FIFO_ERROR OFFSET(7) NUMBITS(1) [],
            ],

            IER [
                RECV_DATA_AVAILABLE OFFSET(0) NUMBITS(1) [],
                TRANS_HOLD_EMPTY OFFSET(1) NUMBITS(1) [],
                RECV_LINE_STATUS OFFSET(2) NUMBITS(1) [],
                MODEM_STATUS OFFSET(3) NUMBITS(1) [],
                PROG_THRE OFFSET(5) NUMBITS(1) [],
            ],

            LCR [
                WORD_LENGTH OFFSET(0) NUMBITS(2) [],
                STOP_BITS OFFSET(2) NUMBITS(1) [],
                PARITY_ENABLE OFFSET(3) NUMBITS(1) [],
                EVEN_PARITY OFFSET(4) NUMBITS(1) [],
                STICK_PARITY OFFSET(5) NUMBITS(1) [],
                BREAK_CONTROL OFFSET(6) NUMBITS(1) [],
                DLAB OFFSET(7) NUMBITS(1) [],
            ],

            FCR [
                ENABLE OFFSET(0) NUMBITS(1) [],
                CLEAR_RX OFFSET(1) NUMBITS(1) [],
                CLEAR_TX OFFSET(2) NUMBITS(1) [],
                TRIGGER_LEVEL OFFSET(6) NUMBITS(2) [],
            ],

            IIR [
                NO_INTERRUPT_PENDING OFFSET(0) NUMBITS(1) [],
                INTERRUPT_ID OFFSET(1) NUMBITS(3) [],
            ],
        ];
    }
}

const IIR_ID_MODEM_STATUS: u32 = 0b000;
const IIR_ID_TX_EMPTY: u32 = 0b001;
const IIR_ID_RX_AVAILABLE: u32 = 0b010;
const IIR_ID_RX_LINE_STATUS: u32 = 0b011;
const IIR_ID_RX_TIMEOUT: u32 = 0b110;
const MAX_PENDING_INTERRUPTS_TO_CLEAR: usize = 16;

// The bit fields describe the register file, not the access width: every field
// sits in the low 8 bits of a register in both layouts.
define_ns16x50_registers!(u32);

/// Where a UART's register block lives.
///
/// Boards whose console address is a compile-time fact use `Fixed`, as before.
/// A board that learns the address from firmware description at run time uses
/// `Dynamic`, and the address is resolved on every access instead of being
/// frozen into the device.
pub enum UartBase {
    Fixed(usize),
    Dynamic(fn() -> usize),
}

impl UartBase {
    #[inline]
    fn get(&self) -> usize {
        match self {
            Self::Fixed(base) => *base,
            Self::Dynamic(base) => base(),
        }
    }
}

pub struct Ns16x50 {
    base: UartBase,
    layout: UartLayout,
}

impl Ns16x50 {
    pub const fn new(base: usize, layout: RegLayout) -> Self {
        Self {
            base: UartBase::Fixed(base),
            layout: UartLayout::Fixed(layout),
        }
    }

    /// Build a console whose address is only known at run time. `base` is
    /// consulted on every access, so it must read from a value that is set
    /// before the first use and stable afterwards.
    pub const fn dynamic(base: fn() -> usize, layout: fn() -> RegLayout) -> Self {
        Self {
            base: UartBase::Dynamic(base),
            layout: UartLayout::Dynamic(layout),
        }
    }

    #[inline]
    fn registers(&self) -> Registers {
        Registers {
            base: self.base.get(),
            layout: self.layout.get(),
        }
    }

    #[inline]
    fn set_fcr(&self, value: u32) {
        self.registers().write(Reg::Fcr, value);
    }

    #[inline]
    fn iir(&self) -> u32 {
        // IIR is the read side of FCR's address.
        self.registers().read(Reg::Fcr)
    }

    #[inline]
    fn lcr(&self) -> u32 {
        self.registers().read(Reg::Lcr)
    }

    #[inline]
    fn set_lcr(&self, value: u32) {
        self.registers().write(Reg::Lcr, value);
    }

    #[inline]
    fn set_mcr(&self, value: u32) {
        self.registers().write(Reg::Mcr, value);
    }

    fn set_interrupt_enable(&self, intr: super::InterruptType, enable: bool) {
        let registers = self.registers();
        match intr {
            super::InterruptType::Rx => {
                let bits = IER::RECV_DATA_AVAILABLE::SET.value | IER::RECV_LINE_STATUS::SET.value;
                registers.assign_bits(Reg::Ier, bits, enable);
            }
            super::InterruptType::Tx => {
                registers.assign_bits(Reg::Ier, IER::TRANS_HOLD_EMPTY::SET.value, enable);
            }
            super::InterruptType::All => {
                self.set_interrupt_enable(super::InterruptType::Rx, enable);
                self.set_interrupt_enable(super::InterruptType::Tx, enable);
            }
            _ => {}
        }
    }

    fn clear_pending_interrupt(&self, iir: u32) -> bool {
        match (iir >> 1) & 0b111 {
            IIR_ID_RX_LINE_STATUS => {
                let _ = self.registers().read(Reg::Lsr);
                true
            }
            IIR_ID_RX_AVAILABLE | IIR_ID_RX_TIMEOUT => {
                while !self.is_rx_fifo_empty() {
                    let _ = self.registers().read(Reg::Rbr);
                }
                true
            }
            IIR_ID_TX_EMPTY => false,
            IIR_ID_MODEM_STATUS => {
                let _ = self.registers().read(Reg::Msr);
                true
            }
            _ => true,
        }
    }
}

impl Configuration<super::UartConfig> for Ns16x50 {
    type Target = ();
    fn configure(&self, param: &super::UartConfig) -> blueos_hal::err::Result<()> {
        let word_length = match param.data_bits {
            super::DataBits::DataBits5 => 0b00,
            super::DataBits::DataBits6 => 0b01,
            super::DataBits::DataBits7 => 0b10,
            super::DataBits::DataBits8 => 0b11,
            super::DataBits::DataBits9 => return Err(HalError::InvalidParam),
        };

        let stop_bits = match param.stop_bits {
            super::StopBits::DataBits1 => 0,
            super::StopBits::DataBits2 => 1,
            super::StopBits::DataBits1_5 if param.data_bits == super::DataBits::DataBits5 => 1,
            super::StopBits::DataBits0_5 | super::StopBits::DataBits1_5 => {
                return Err(HalError::InvalidParam);
            }
        };

        let parity = match param.parity {
            super::Parity::None => 0,
            super::Parity::Odd => 1 << 3,
            super::Parity::Even => (1 << 3) | (1 << 4),
            super::Parity::Mark => (1 << 3) | (1 << 5),
            super::Parity::Space => (1 << 3) | (1 << 4) | (1 << 5),
        };

        if param.flow_ctrl != super::FlowCtrl::None {
            return Err(HalError::NotSupport);
        }

        self.set_lcr(word_length | (stop_bits << 2) | parity);
        Ok(())
    }
}

impl Uart<super::UartConfig, (), super::InterruptType, super::UartCtrlStatus> for Ns16x50 {
    fn set_break_signal(&self, enable: bool) -> Result<()> {
        let mut lcr = self.lcr();
        if enable {
            lcr |= 1 << 6;
        } else {
            lcr &= !(1 << 6);
        }
        self.set_lcr(lcr);
        Ok(())
    }
}

impl Has8bitDataReg for Ns16x50 {
    fn read_data8(&self) -> Result<u8> {
        if !self.is_data_ready() {
            return Err(HalError::NotReady);
        }

        let status = self.registers().read(Reg::Lsr);
        if LSR::FRAMING_ERROR.is_set(status)
            || LSR::OVERRUN_ERROR.is_set(status)
            || LSR::PARITY_ERROR.is_set(status)
            || LSR::RECV_FIFO_ERROR.is_set(status)
        {
            Err(blueos_hal::err::HalError::IoError)
        } else {
            Ok(self.registers().read(Reg::Rbr) as u8)
        }
    }

    fn write_data8(&self, data: u8) {
        self.registers().write(Reg::Rbr, data as u32);
    }

    fn is_data_ready(&self) -> bool {
        LSR::DATA_READY.is_set(self.registers().read(Reg::Lsr))
    }
}

impl HasLineStatusReg for Ns16x50 {
    fn is_bus_busy(&self) -> bool {
        !LSR::TRANS_EMPTY.is_set(self.registers().read(Reg::Lsr))
    }
}

impl HasFifo for Ns16x50 {
    fn enable_fifo(&self, num: u8) -> blueos_hal::err::Result<()> {
        let trigger_level = match num {
            1 => 0,
            4 => 1,
            8 => 2,
            14 => 3,
            _ => return Err(HalError::InvalidParam),
        };

        self.set_fcr(1 | (1 << 1) | (1 << 2) | (trigger_level << 6));
        Ok(())
    }

    fn is_tx_fifo_full(&self) -> bool {
        !LSR::TRANS_HOLD_REG_EMPTY.is_set(self.registers().read(Reg::Lsr))
    }

    fn is_rx_fifo_empty(&self) -> bool {
        !LSR::DATA_READY.is_set(self.registers().read(Reg::Lsr))
    }
}

impl HasInterruptReg for Ns16x50 {
    type InterruptType = super::InterruptType;

    fn clear_interrupt(&self, int_type: Self::InterruptType) {
        match int_type {
            super::InterruptType::Rx => {
                let iir = self.iir();
                match (iir >> 1) & 0b111 {
                    IIR_ID_RX_AVAILABLE | IIR_ID_RX_LINE_STATUS | IIR_ID_RX_TIMEOUT
                        if iir & 1 == 0 =>
                    {
                        self.clear_pending_interrupt(iir);
                    }
                    _ => {
                        let _ = self.registers().read(Reg::Lsr);
                    }
                }
            }
            super::InterruptType::Tx => {
                let iir = self.iir();
                if iir & 1 == 0 && (iir >> 1) & 0b111 == IIR_ID_TX_EMPTY {
                    let _ = iir;
                }
            }
            super::InterruptType::All => {
                for _ in 0..MAX_PENDING_INTERRUPTS_TO_CLEAR {
                    let iir = self.iir();
                    if iir & 1 != 0 {
                        break;
                    }
                    if !self.clear_pending_interrupt(iir) {
                        break;
                    }
                }
                if LSR::DATA_READY.is_set(self.registers().read(Reg::Lsr))
                    || LSR::RECV_FIFO_ERROR.is_set(self.registers().read(Reg::Lsr))
                {
                    let _ = self.registers().read(Reg::Lsr);
                }
            }
            _ => {}
        }
    }

    fn disable_interrupt(&self, intr: Self::InterruptType) {
        self.set_interrupt_enable(intr, false);
    }

    fn enable_interrupt(&self, intr: Self::InterruptType) {
        self.set_interrupt_enable(intr, true);
    }

    fn get_interrupt(&self) -> Self::InterruptType {
        let iir = self.iir();
        if iir & 1 != 0 {
            return super::InterruptType::Unknown;
        }

        match (iir >> 1) & 0b111 {
            IIR_ID_TX_EMPTY => super::InterruptType::Tx,
            IIR_ID_RX_AVAILABLE | IIR_ID_RX_LINE_STATUS | IIR_ID_RX_TIMEOUT => {
                super::InterruptType::Rx
            }
            IIR_ID_MODEM_STATUS => super::InterruptType::Unknown,
            _ => super::InterruptType::Unknown,
        }
    }
}

unsafe impl Sync for Ns16x50 {}
unsafe impl Send for Ns16x50 {}

impl PlatPeri for Ns16x50 {
    fn enable(&self) {
        self.set_mcr((1 << 0) | (1 << 1) | (1 << 3));
    }

    fn disable(&self) {
        self.disable_interrupt(super::InterruptType::All);
        self.set_mcr(0);
    }
}

pub struct Ns16x50Isr<T: Sync + 'static> {
    base: UartBase,
    layout: UartLayout,
    pub data: &'static T,
    pub tx_isr: Option<fn(&T)>,
    pub rx_isr: Option<fn(&T)>,
}

impl<T: Sync + 'static> Ns16x50Isr<T> {
    pub const fn new(
        base: usize,
        layout: RegLayout,
        data: &'static T,
        tx_isr: Option<fn(&T)>,
        rx_isr: Option<fn(&T)>,
    ) -> Self {
        Self {
            base: UartBase::Fixed(base),
            layout: UartLayout::Fixed(layout),
            data,
            tx_isr,
            rx_isr,
        }
    }

    /// Handle interrupts for a UART whose address is only known at run time.
    pub const fn dynamic(
        base: fn() -> usize,
        layout: fn() -> RegLayout,
        data: &'static T,
        tx_isr: Option<fn(&T)>,
        rx_isr: Option<fn(&T)>,
    ) -> Self {
        Self {
            base: UartBase::Dynamic(base),
            layout: UartLayout::Dynamic(layout),
            data,
            tx_isr,
            rx_isr,
        }
    }
}

impl<T: Sync> IsrDesc for Ns16x50Isr<T> {
    fn service_isr(&self) {
        // The base was supplied by whoever built this handler and points at
        // the UART's register block for the kernel's lifetime; `Registers`
        // only dereferences it in the accesses below.
        let registers = Registers {
            base: self.base.get(),
            layout: self.layout.get(),
        };

        for _ in 0..MAX_PENDING_INTERRUPTS_TO_CLEAR {
            let iir = registers.read(Reg::Fcr);
            if iir & 1 != 0 {
                break;
            }

            match (iir >> 1) & 0b111 {
                IIR_ID_RX_LINE_STATUS => {
                    let _ = registers.read(Reg::Lsr);
                    if let Some(rx_isr) = self.rx_isr {
                        rx_isr(self.data);
                    }
                }
                IIR_ID_RX_AVAILABLE | IIR_ID_RX_TIMEOUT => {
                    if let Some(rx_isr) = self.rx_isr {
                        rx_isr(self.data);
                    }
                }
                IIR_ID_TX_EMPTY => {
                    if let Some(tx_isr) = self.tx_isr {
                        tx_isr(self.data);
                    }
                }
                IIR_ID_MODEM_STATUS => {
                    let _ = registers.read(Reg::Msr);
                }
                _ => break,
            }
        }
    }
}
