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

// TODO: Use safe_mmio.

pub(crate) type CallbackFn = extern "C" fn(irqno: usize) -> i32;

/// Privilege mode a PLIC target context delivers interrupts to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlicPrivilege {
    Machine,
    Supervisor,
}

pub struct Plic {
    base: *mut u32,
}

impl Plic {
    /// Enable-bitmap block for context 0.
    const ENABLE_BASE: usize = 0x2000;
    /// Byte stride between enable bitmaps of adjacent contexts.
    const ENABLE_STRIDE: usize = 0x80;
    /// Context 0's threshold/claim block.
    const CONTEXT_BASE: usize = 0x20_0000;
    /// Byte stride between threshold/claim blocks of adjacent contexts.
    const CONTEXT_STRIDE: usize = 0x1000;

    pub const fn new(base: usize) -> Self {
        Self {
            base: unsafe { base as *mut u32 },
        }
    }

    /// Standard PLIC context numbering on platforms with S-mode: each hart
    /// owns two contexts, `2 * hart` for M-mode and `2 * hart + 1` for S-mode.
    ///
    /// QEMU `virt` (and the SiFive PLIC binding) lay out thresholds/claims at
    /// `CONTEXT_BASE + context * CONTEXT_STRIDE` and enable bitmaps at
    /// `ENABLE_BASE + context * ENABLE_STRIDE`.
    pub const fn context_for(hart: usize, privilege: PlicPrivilege) -> usize {
        hart * 2
            + match privilege {
                PlicPrivilege::Machine => 0,
                PlicPrivilege::Supervisor => 1,
            }
    }

    fn enable_offset(context: usize, irq: u32) -> isize {
        (Self::ENABLE_BASE + context * Self::ENABLE_STRIDE + (irq as usize / 32) * 4) as isize
    }

    fn claim_offset(context: usize) -> isize {
        (Self::CONTEXT_BASE + context * Self::CONTEXT_STRIDE + 4) as isize
    }

    fn threshold_offset(context: usize) -> isize {
        (Self::CONTEXT_BASE + context * Self::CONTEXT_STRIDE) as isize
    }

    pub fn init(&self) {}

    pub fn set_priority(&self, irq: u32, prio: u32) {
        debug_assert!(irq > 0);
        unsafe { self.base.offset(irq as isize).write_volatile(prio) };
    }

    /// Legacy context-indexed enable used by the existing M-mode board glue.
    /// The context number is `cpu_id` exactly as before (context 0 on a
    /// single-hart board). New code that knows the privilege should use
    /// [`Self::enable_for`] or [`Self::enable_context`].
    pub fn enable(&self, cpu_id: usize, irq: u32) {
        self.enable_context(cpu_id, irq)
    }

    /// Enable `irq` for a `(hart, privilege)` context.
    pub fn enable_for(&self, hart: usize, privilege: PlicPrivilege, irq: u32) {
        self.enable_context(Self::context_for(hart, privilege), irq)
    }

    /// Enable `irq` for a raw PLIC context number.
    pub fn enable_context(&self, context: usize, irq: u32) {
        debug_assert!(irq > 0);
        unsafe {
            let ptr = self.base.byte_offset(Self::enable_offset(context, irq));
            let old = ptr.read_volatile();
            ptr.write_volatile(old | (1 << (irq % 32)));
        }
    }

    pub fn disable(&self, cpu_id: usize, irq: u32) {
        self.disable_context(cpu_id, irq)
    }

    /// Disable `irq` for a `(hart, privilege)` context.
    pub fn disable_for(&self, hart: usize, privilege: PlicPrivilege, irq: u32) {
        self.disable_context(Self::context_for(hart, privilege), irq)
    }

    /// Disable `irq` for a raw PLIC context number.
    pub fn disable_context(&self, context: usize, irq: u32) {
        debug_assert!(irq > 0);
        unsafe {
            let ptr = self.base.byte_offset(Self::enable_offset(context, irq));
            let old = ptr.read_volatile();
            ptr.write_volatile(old & !(1 << (irq % 32)));
        }
    }

    pub fn claim(&self, cpu_id: usize) -> u32 {
        self.claim_context(cpu_id)
    }

    /// Claim the highest-priority pending interrupt for a `(hart, privilege)`.
    pub fn claim_for(&self, hart: usize, privilege: PlicPrivilege) -> u32 {
        self.claim_context(Self::context_for(hart, privilege))
    }

    /// Claim for a raw PLIC context number.
    pub fn claim_context(&self, context: usize) -> u32 {
        unsafe {
            self.base
                .byte_offset(Self::claim_offset(context))
                .read_volatile()
        }
    }

    pub fn complete(&self, cpu_id: usize, irq: u32) {
        self.complete_context(cpu_id, irq)
    }

    /// Complete `irq` for a `(hart, privilege)` context.
    pub fn complete_for(&self, hart: usize, privilege: PlicPrivilege, irq: u32) {
        self.complete_context(Self::context_for(hart, privilege), irq)
    }

    /// Complete for a raw PLIC context number.
    pub fn complete_context(&self, context: usize, irq: u32) {
        unsafe {
            self.base
                .byte_offset(Self::claim_offset(context))
                .write_volatile(irq);
        }
    }

    pub fn set_threshold(&self, cpu_id: usize, val: u32) {
        self.set_threshold_context(cpu_id, val)
    }

    /// Set the priority threshold for a `(hart, privilege)` context.
    pub fn set_threshold_for(&self, hart: usize, privilege: PlicPrivilege, val: u32) {
        self.set_threshold_context(Self::context_for(hart, privilege), val)
    }

    /// Set the priority threshold for a raw PLIC context number.
    pub fn set_threshold_context(&self, context: usize, val: u32) {
        unsafe {
            self.base
                .byte_offset(Self::threshold_offset(context))
                .write_volatile(val);
        }
    }
}

unsafe impl Send for Plic {}
unsafe impl Sync for Plic {}

#[cfg(test)]
mod tests {
    use super::{Plic, PlicPrivilege};
    use blueos_test_macro::test;

    #[test]
    fn contexts_follow_the_two_contexts_per_hart_layout() {
        assert_eq!(Plic::context_for(0, PlicPrivilege::Machine), 0);
        assert_eq!(Plic::context_for(0, PlicPrivilege::Supervisor), 1);
        assert_eq!(Plic::context_for(1, PlicPrivilege::Machine), 2);
        assert_eq!(Plic::context_for(3, PlicPrivilege::Supervisor), 7);
    }

    #[test]
    fn contexts_do_not_overlap_between_privileges() {
        for hart in 0..8 {
            let m = Plic::context_for(hart, PlicPrivilege::Machine);
            let s = Plic::context_for(hart, PlicPrivilege::Supervisor);
            assert_ne!(m, s);
            assert_eq!(s, m + 1);
        }
    }

    #[test]
    fn register_offsets_separate_contexts() {
        assert_eq!(Plic::enable_offset(0, 1), 0x2000);
        assert_eq!(Plic::enable_offset(1, 1), 0x2080);
        assert_eq!(Plic::claim_offset(0), 0x20_0004);
        assert_eq!(Plic::claim_offset(1), 0x20_1004);
        assert_eq!(Plic::threshold_offset(1), 0x20_1000);
        // IRQ 33 shares the second enable word (word index 1).
        assert_eq!(Plic::enable_offset(0, 33), 0x2004);
    }
}
